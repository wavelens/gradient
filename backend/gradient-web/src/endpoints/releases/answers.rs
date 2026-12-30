/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Multipart, State};
use axum::{Extension, Json};
use gradient_api_types::{
    AnswerGroup, AnswerRequest, AnswerScope, AnswersRequest, HistoryAnswer, LicenseLookupAnswer,
    LicenseLookupRequest, PackageField, SaveAnswersResponse, SbomPreview, UndoAnswersRequest,
};
use gradient_ci::product_releases::{
    publish_state, queue_release_open_question_recount,
    reread_project_release_store_paths_without_sbom,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::product_releases::of_products;
use gradient_db::products::lock_project_rows;
use gradient_db::sbom::answer_reads::load_release_answer_groups;
use gradient_db::sbom::answer_releases::{
    applies_to_one_release, releases_receiving_answers, scope_of_stored_answer,
};
use gradient_db::sbom::answers::{
    AnswerSaveRefusal, MergedReleaseAnswers, named_package,
    save_package_field_overrides_with_expiry, undo_answer_group,
};
use gradient_db::sbom::release_values::merge_open_question_versions;
use gradient_db::sbom::{SbomPurpose, load_release_inputs_with_permit, write_merged_sbom};
use gradient_sbom::{ADDED_INSIDE, BillOfMaterials, MergeSbomInput, read_uploaded_sbom};
use gradient_scheduler::Scheduler;
use gradient_sources::package_license;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, DbErr, TransactionTrait};
use serde::Deserialize;

use super::multipart_upload::{
    parse_uploaded_file_blocking, read_upload_fields_and_file_with_size_limit,
};
use super::package_origins::{lookup_package_ids, select_license_lookup_packages};
use super::sbom::{
    PageBeforeChange, ReleaseDependencyHashes, ReleasePackagesSnapshot, load_ready_merge_input,
    load_ready_merge_input_from_earlier_runs, load_sbom_package_changes,
};
use super::sbom_page::{build_package_rows, summarize_answer};
use super::{EDIT_PRODUCTS, READ, ReleaseAccessContext, build_product_release_audit_log_json};
use crate::access::Caller;
use crate::audit::Audit;
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::endpoints::sbom_settings::refusal::{MAX_LOOKUP_PACKAGES, SbomRefusal};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::{DependencyClosurePermit, JsonBody, Path, Query};
use crate::helpers::{OptionExt, ok_json};
use crate::resource::Resource;
use crate::upload_body::UploadBody;

const MAX_SAVE_TRIES: usize = 8;
const HISTORY_PAGE_SIZE: u32 = 200;
const UPLOADED_SBOM: &str = "uploaded_sbom";

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SavedAnswersQuery {
    /// Shows only entries older than the one with this `answer_group_id`.
    #[param(required = false)]
    pub before: Option<Uuid>,
}

#[expect(dead_code, reason = "only the API description can use this form")]
#[derive(utoipa::ToSchema)]
pub(crate) struct SupplierSbomForm {
    /// The CycloneDX or SPDX file, at most 7 MiB.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
    /// Package id from the SBOM of the release.
    package: String,
    /// The value of `question` in the open question.
    question: String,
    /// The `evaluation` of the release SBOM. Only omit this field when the value is null.
    evaluation: Option<EvaluationId>,
    /// The `change_key` of the page or of the last reply. All packages appear in the reply if this value is missing or another user changed something after that.
    change_key: Option<String>,
    reason: Option<String>,
}

#[expect(dead_code, reason = "only the API description can use this form")]
#[derive(utoipa::ToSchema)]
pub(crate) struct SbomPreviewForm {
    /// The CycloneDX or SPDX file, at most 7 MiB.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

impl From<AnswerSaveRefusal> for WebError {
    fn from(refusal: AnswerSaveRefusal) -> Self {
        use AnswerSaveRefusal::*;
        match refusal {
            Lock(error) => error.into(),
            Database(error) => error.into(),
            ReleaseNotFound => Self::not_found(Resource::Release),
            AnswersNotFound => Self::not_found(Resource::Answers),
            BuildChangedAfterLoad => {
                Self::Conflict(ErrorCode::RELEASE_CHANGED_MEANWHILE, refusal.to_string())
            }
            AlreadyUndone => Self::Conflict(ErrorCode::ANSWERS_ALREADY_UNDONE, refusal.to_string()),
            AnswersChangedConcurrently => Self::Conflict(ErrorCode::CONFLICT, refusal.to_string()),
            _ => Self::BadRequest(ErrorCode::INPUT_VALIDATION, refusal.to_string()),
        }
    }
}

async fn load_releases_for_new_answers<C: ConnectionTrait>(
    db: &C,
    saved: &[PackageFieldOverrideId],
) -> WebResult<(Uuid, Vec<MProductRelease>)> {
    let saved = gradient_db::lookup::by_ids::<EPackageFieldOverride, _>(db, saved).await?;
    let group = saved.values().next().map(|answer| answer.answer_group_id);
    let releases: HashSet<ProductReleaseId> =
        saved.values().filter_map(|answer| answer.release).collect();
    let releases: Vec<ProductReleaseId> = releases.into_iter().collect();
    let releases = gradient_db::lookup::by_ids::<EProductRelease, _>(db, &releases).await?;
    let group = group.or_not_found(Resource::Answers)?;
    Ok((group, releases.into_values().collect()))
}

async fn save_answers_once(
    db: &DbContext,
    project: ProjectId,
    release: &MProductRelease,
    merged: &MergedReleaseAnswers,
    user: UserId,
    request: AnswersRequest,
) -> WebResult<Option<(Uuid, ReleaseDependencyHashes)>> {
    let names_package = request.answers.iter().any(|a| named_package(a).is_some());
    let tx = db.web_db.begin().await?;
    lock_project_rows(&tx, &[project]).await?;
    let mut shown = ReleasePackagesSnapshot::load(&tx, release.id).await?;
    let before = shown.release_dependency_hash(&tx).await?;
    let saved =
        save_package_field_overrides_with_expiry(&tx, project, release, merged, user, request)
            .await;
    let saved = match saved {
        Err(AnswerSaveRefusal::AnswersChangedConcurrently) => return Ok(None),
        saved => saved?,
    };
    let (group, mut releases) = load_releases_for_new_answers(&tx, &saved).await?;
    if !releases.iter().any(|other| other.id == release.id) {
        releases.push(release.clone());
    }
    let mut read_again = Vec::new();
    if names_package {
        read_again = reread_project_release_store_paths_without_sbom(
            &tx,
            project,
            Some(UserOrApiKey::User(user)),
            &releases,
        )
        .await?;
        shown = shown.with_restarted_reading(&tx).await?;
    } else {
        queue_release_open_question_recount(&tx, &releases).await?;
    }
    let after = shown.release_dependency_hash(&tx).await?;
    tx.commit().await?;
    for (product, release) in read_again {
        publish_state(db, &product, &[release]);
    }
    Ok(Some((group, ReleaseDependencyHashes { before, after })))
}

async fn build_added_package_boms(
    db: &DbContext,
    release: &MProductRelease,
    bom: &BillOfMaterials,
    request: &AnswersRequest,
    mut permit: DependencyClosurePermit,
) -> WebResult<(
    HashMap<ProductReleaseId, (MProductRelease, BillOfMaterials)>,
    DependencyClosurePermit,
)> {
    let is_added_inside = |answer: &&AnswerRequest| {
        answer.field == PackageField::AddedPackages
            && answer.question.as_deref() == Some(ADDED_INSIDE)
    };
    let answers = request.answers.iter().filter(is_added_inside);
    let asked: HashSet<&str> = answers.map(|answer| &*answer.package).collect();
    let packages = bom.packages.iter();
    let answer_keys: HashSet<String> = packages
        .filter(|package| asked.contains(&*package.id))
        .map(|package| package.answer_key.clone())
        .collect();
    let mut boms = HashMap::new();
    if answer_keys.is_empty() {
        return Ok((boms, permit));
    }
    let releases = of_products(&db.web_db, &[release.product]).await?;
    let receiving = releases_receiving_answers(&releases, release.id, &request.other_release_ids)
        .map_err(AnswerSaveRefusal::from)?;
    for other in releases {
        if !receiving.contains(&other.id) {
            continue;
        }
        let mapping = &db.store_path_mapping;
        let purpose = SbomPurpose::Release(&other);
        let permits = permit.semaphore();
        let acquire = async || DependencyClosurePermit::acquire(&permits).await;
        let (input, held_permit) =
            load_release_inputs_with_permit(&db.web_db, mapping, purpose, permit, acquire).await?;
        permit = held_permit;
        let Some(input) = input else {
            continue;
        };
        let answer_keys = answer_keys.clone();
        let bom = write_merged_sbom(input, move |bom| {
            let packages = bom.packages.iter();
            BillOfMaterials {
                packages: packages
                    .filter(|package| answer_keys.contains(&package.answer_key))
                    .cloned()
                    .collect(),
                ..Default::default()
            }
        });
        boms.insert(other.id, (other.clone(), bom.await?));
    }
    Ok((boms, permit))
}

async fn merge_input_with_package_rows(
    db: &DbContext,
    input: MergeSbomInput,
    product: ProductId,
) -> Result<(BillOfMaterials, PageBeforeChange), DbErr> {
    let public = select_license_lookup_packages(db, &input);
    write_merged_sbom(input, move |bom| {
        let questions = merge_open_question_versions(bom, product);
        let before = PageBeforeChange {
            packages: build_package_rows(bom, &questions, &public),
            unread_lock_files_checksum: bom.unread_lock_files_checksum.clone(),
        };
        (bom.clone(), before)
    })
    .await
}

async fn merge_sbom_and_save_answers_with_retry(
    db: &DbContext,
    scheduler: &Scheduler,
    ctx: &ReleaseAccessContext,
    user: UserId,
    request: AnswersRequest,
    mut permit: DependencyClosurePermit,
) -> WebResult<(
    Uuid,
    (PageBeforeChange, ReleaseDependencyHashes),
    DependencyClosurePermit,
)> {
    if ctx.release.evaluation != request.evaluation {
        return Err(AnswerSaveRefusal::BuildChangedAfterLoad.into());
    }
    for _ in 0..MAX_SAVE_TRIES {
        let (project, release) = (ctx.project.id, ctx.release.id);
        let ready = load_ready_merge_input(db, scheduler, project, release, permit).await?;
        let (release, input, held_permit) = ready.map_err(SbomRefusal::NotReady)?;
        permit = held_permit;
        let answers = input.overrides.clone();
        let (bom, before) = merge_input_with_package_rows(db, input, release.product).await?;
        let (other_release_boms, held_permit) =
            build_added_package_boms(db, &release, &bom, &request, permit).await?;
        permit = held_permit;
        let merged = MergedReleaseAnswers {
            bom,
            answers,
            other_release_boms,
        };
        let saved =
            save_answers_once(db, ctx.project.id, &release, &merged, user, request.clone()).await?;
        if let Some((group, own_change)) = saved {
            return Ok((group, (before, own_change), permit));
        }
    }
    Err(SbomRefusal::AnswersChangedConcurrently.into())
}

fn build_answer_change_audit_log_json(
    ctx: &ReleaseAccessContext,
    group: Uuid,
    answers: &[AnswerRequest],
) -> serde_json::Value {
    let mut metadata = build_product_release_audit_log_json(&ctx.product, &ctx.release);
    metadata["answer_group_id"] = group.to_string().into();
    if !answers.is_empty() {
        let answers = answers.iter().map(|answer| {
            serde_json::json!({
                "package": answer.package,
                "field": answer.field,
                "question": answer.question,
                "value": summarize_answer(answer.field, &answer.value),
            })
        });
        metadata["answers"] = answers.collect();
    }
    metadata
}

#[utoipa::path(
    get,
    path = "/releases/{release}/answers",
    operation_id = "listReleaseAnswers",
    tag = "releases",
    summary = "List answers",
    description = "Lists the answers for this release, newest first. Answers that a user saved together form one entry. The server returns at most 200 entries. Pass the id of the last entry as `before` to fetch older entries. Anyone with read access to this task can call this endpoint.",
    params(("release" = ProductReleaseId, Path), SavedAnswersQuery),
    responses((status = OK, description = "Saved answers, newest first", body = Vec<AnswerGroup>), WebError)
)]
pub async fn list_release_answers(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(release): Path<ProductReleaseId>,
    Query(query): Query<SavedAnswersQuery>,
) -> WebResult<Json<BaseResponse<Vec<AnswerGroup>>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key.as_ref(), READ).await?;
    let project = ctx.project.id;
    let saved = load_release_answer_groups(
        &state.web_db,
        project,
        release,
        query.before,
        HISTORY_PAGE_SIZE,
    )
    .await?;
    let releases = of_products(&state.web_db, &[ctx.release.product]).await?;
    let shown = |user: Option<String>| user.filter(|_| ctx.show_people);
    let mut groups: Vec<AnswerGroup> = Vec::new();
    for answer in saved {
        let for_all_products = !applies_to_one_release(&answer.answer_key, answer.field);
        let value = summarize_answer(answer.field, &answer.value);
        let entry = HistoryAnswer {
            package: answer.answer_key,
            field: answer.field,
            question: answer.question,
            value,
            reason: answer.reason,
            displayed_question: None,
            full_typed_value: None,
        };
        match groups.last_mut() {
            Some(group) if group.answer_group_id == answer.answer_group_id => {
                if for_all_products {
                    group.release_scope = AnswerScope::AllProducts;
                    group.other_releases.clear();
                }
                group.answers.push(entry);
            }
            _ => {
                let (release_scope, other_releases) = if for_all_products {
                    (AnswerScope::AllProducts, Vec::new())
                } else {
                    let stored = answer.releases.into_iter().map(ProductReleaseId::from);
                    scope_of_stored_answer(&releases, &ctx.release, &stored.collect())
                };
                groups.push(AnswerGroup {
                    answer_group_id: answer.answer_group_id,
                    user: shown(answer.created_by),
                    created_at: answer.created_at,
                    undone_by: shown(answer.undone_by),
                    undone_at: answer.undone_at,
                    release_scope,
                    other_releases,
                    answers: vec![entry],
                });
            }
        }
    }
    Ok(ok_json(groups))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/answers",
    operation_id = "createReleaseAnswers",
    tag = "releases",
    summary = "Save answers",
    description = "Saves answers to open questions or corrects values. If one answer is wrong, the server saves none. Most answers apply to every product in the project. The product license, packages that aren't part of the product, added packages and needed software apply to this release and to the releases in `other_release_ids`. Answers for the release with the highest version also apply to the next release. The response is `409` with code `release_changed_meanwhile` if the release got another `evaluation` or if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. The caller needs `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = AnswersRequest,
    responses((status = OK, description = "The changed SBOM", body = SaveAnswersResponse), WebError)
)]
pub async fn save_release_answers(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
    JsonBody(body): JsonBody<AnswersRequest>,
) -> WebResult<Json<BaseResponse<SaveAnswersResponse>>> {
    let db = state.db();
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let is_upload = |answer: &AnswerRequest| answer.value.get(UPLOADED_SBOM).is_some();
    if body.answers.iter().any(is_upload) {
        return Err(SbomRefusal::UploadedSbomInAnswers.into());
    }
    let permits = &state.memory.dependency_closure_permits;
    let permit = DependencyClosurePermit::acquire(permits).await?;
    let saved =
        save_and_audit_answers(&db, &scheduler, &ctx, user.id, &audit, body, permit).await?;
    Ok(ok_json(saved))
}

async fn save_and_audit_answers(
    db: &DbContext,
    scheduler: &Scheduler,
    ctx: &ReleaseAccessContext,
    user: UserId,
    audit: &Audit,
    request: AnswersRequest,
    permit: DependencyClosurePermit,
) -> WebResult<SaveAnswersResponse> {
    let (answers, sent) = (request.answers.clone(), request.change_key.clone());
    let (group, change, permit) =
        merge_sbom_and_save_answers_with_retry(db, scheduler, ctx, user, request, permit).await?;
    let metadata = build_answer_change_audit_log_json(ctx, group, &answers);
    audit
        .write(Action::SbomAnswerCreate, ctx.owner(), metadata)
        .await;
    let (project, release) = (ctx.project.id, ctx.release.id);
    Ok(SaveAnswersResponse {
        answer_group_id: group,
        sbom: load_sbom_package_changes(
            db,
            scheduler,
            project,
            release,
            sent.as_deref(),
            change,
            permit,
        )
        .await?,
    })
}

#[utoipa::path(
    post,
    path = "/releases/{release}/answers/{answer_group_id}/undo",
    operation_id = "undoReleaseAnswers",
    tag = "releases",
    summary = "Undo answers",
    description = "Undoes all answers that a user saved together, in every release where they apply. Earlier answers take effect again. Later answers stay unchanged. The response is `409` with code `answers_already_undone` when a user already undid them. The response is `409` with code `release_changed_meanwhile` if the release got another `evaluation` or if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. The caller must have `editProducts` permission.",
    params(("release" = ProductReleaseId, Path), ("answer_group_id" = Uuid, Path)),
    request_body = UndoAnswersRequest,
    responses((status = OK, description = "The changed SBOM", body = SaveAnswersResponse), WebError)
)]
pub async fn undo_saved_answers(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path((release, group)): Path<(ProductReleaseId, Uuid)>,
    JsonBody(body): JsonBody<UndoAnswersRequest>,
) -> WebResult<Json<BaseResponse<SaveAnswersResponse>>> {
    let db = state.db();
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let permits = &state.memory.dependency_closure_permits;
    let permit = DependencyClosurePermit::acquire(permits).await?;
    let project = ctx.project.id;
    let ready = load_ready_merge_input_from_earlier_runs(&db, &scheduler, project, release).await?;
    let page_before = match ready {
        Ok((release, input)) => {
            merge_input_with_package_rows(&db, input, release.product)
                .await?
                .1
        }
        Err(_) => PageBeforeChange::default(),
    };
    let tx = db.web_db.begin().await?;
    lock_project_rows(&tx, &[project]).await?;
    let shown = ReleasePackagesSnapshot::load(&tx, release).await?;
    let before = shown.release_dependency_hash(&tx).await?;
    let changed =
        undo_answer_group(&tx, project, &ctx.release, body.evaluation, group, user.id).await?;
    queue_release_open_question_recount(&tx, &changed).await?;
    let after = shown.release_dependency_hash(&tx).await?;
    tx.commit().await?;
    let metadata = build_answer_change_audit_log_json(&ctx, group, &[]);
    audit
        .write(Action::SbomAnswerUndo, ctx.owner(), metadata)
        .await;
    Ok(ok_json(SaveAnswersResponse {
        answer_group_id: group,
        sbom: load_sbom_package_changes(
            &db,
            &scheduler,
            project,
            release,
            body.change_key.as_deref(),
            (page_before, ReleaseDependencyHashes { before, after }),
            permit,
        )
        .await?,
    }))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/uploaded-contents",
    operation_id = "uploadReleasePackageContents",
    tag = "releases",
    summary = "Answer with supplier SBOM",
    description = "Answers a question about the contents of a package with the SBOM of its supplier. The file can be CycloneDX or SPDX. The response is `409` with code `release_changed_meanwhile` if the release got another `evaluation` or if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. The caller needs the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body(content = SupplierSbomForm, content_type = "multipart/form-data"),
    responses((status = OK, description = "The changed SBOM", body = SaveAnswersResponse), WebError)
)]
pub async fn save_supplier_sbom_answer(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
    UploadBody { content, .. }: UploadBody<Multipart>,
) -> WebResult<Json<BaseResponse<SaveAnswersResponse>>> {
    let db = state.db();
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let names = ["package", "question", "evaluation", "change_key", "reason"];
    let mut upload = read_upload_fields_and_file_with_size_limit(content, &names, &[]).await?;
    let package = upload.take_required("package")?;
    let question = upload.take_required("question")?;
    let evaluation = match ctx.release.evaluation {
        None if !upload.fields.contains_key("evaluation") => None,
        _ => Some(upload.take_required("evaluation")?),
    };
    let evaluation = evaluation.map(|id| id.parse()).transpose();
    let evaluation = evaluation.map_err(|_| SbomRefusal::UploadFieldInvalidId("evaluation"))?;
    let (file_name, file) = (upload.file_name, upload.file);
    let read = parse_uploaded_file_blocking(move || {
        let read = read_uploaded_sbom(&file_name, &file)?;
        serde_json::to_value(read.contents).map_err(|error| error.to_string())
    });
    let sbom = read.await?.map_err(SbomRefusal::FileUnreadable)?;
    let permits = &state.memory.dependency_closure_permits;
    let permit = DependencyClosurePermit::acquire(permits).await?;
    let request = AnswersRequest {
        evaluation,
        change_key: upload.fields.remove("change_key"),
        answers: vec![AnswerRequest {
            package,
            field: PackageField::Contents,
            question: Some(question),
            value: serde_json::json!({ UPLOADED_SBOM: sbom }),
            reason: upload.fields.remove("reason"),
        }],
        other_release_ids: Vec::new(),
    };
    let saved =
        save_and_audit_answers(&db, &scheduler, &ctx, user.id, &audit, request, permit).await?;
    Ok(ok_json(saved))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/uploaded-contents/preview",
    operation_id = "previewReleasePackageContents",
    tag = "releases",
    summary = "Preview uploaded SBOM",
    description = "Read the SBOM file and return the product names and versions from the file, plus the package count. The server won't save anything. Requests with unreadable files get a `400` response with the reason. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body(content = SbomPreviewForm, content_type = "multipart/form-data"),
    responses((status = OK, description = "Product and number of packages in the file", body = SbomPreview), WebError)
)]
pub async fn read_supplier_sbom_summary(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(release): Path<ProductReleaseId>,
    UploadBody { content, .. }: UploadBody<Multipart>,
) -> WebResult<Json<BaseResponse<SbomPreview>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let upload = read_upload_fields_and_file_with_size_limit(content, &[], &[]).await?;
    let read =
        parse_uploaded_file_blocking(move || read_uploaded_sbom(&upload.file_name, &upload.file));
    let sbom = read.await?.map_err(SbomRefusal::FileUnreadable)?;
    let package_count = u32::try_from(sbom.contents.packages.len()).unwrap_or(u32::MAX);
    let (product_name, product_version) = sbom
        .product
        .map(|product| (product.name, product.version))
        .unzip();
    Ok(ok_json(SbomPreview {
        product_name,
        product_version: product_version.flatten(),
        package_count,
    }))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/license-lookup",
    operation_id = "lookupReleaseLicenses",
    tag = "releases",
    summary = "Look up missing licenses and creators",
    description = "The server can suggest a license and a creator for packages that lack either. Suggestions come from the address in server setting `sbom.license_api_address`, with the public deps.dev database as the default. The creator is the owner of the source repository that the database names for the package. The `creator` field is null if the database has no repository or if the host is not a known source code host. Names of private packages never leave the server. The server can send the name and version for Cargo packages from crates.io. The server can send only the SHA-512 checksum for npm packages that have this checksum in the lockfile. The server can send the name and version of npm packages from the public registry that have no checksum in the lockfile, but only for packages without a scope such as `@acme`. The server does not look up other packages, such as Go modules. The SBOM response can use `license_lookup_available` to show packages that the server can look up. Other packages have null values for `license` and `creator`. `retryable` can be true for a package when the database cannot return an answer. Administrators can disable lookups. The response can use `403` in that case. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = LicenseLookupRequest,
    responses((status = OK, description = "One suggestion per package of the request", body = Vec<LicenseLookupAnswer>), WebError)
)]
pub async fn lookup_release_licenses(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
    permit: DependencyClosurePermit,
    JsonBody(body): JsonBody<LicenseLookupRequest>,
) -> WebResult<Json<BaseResponse<Vec<LicenseLookupAnswer>>>> {
    let db = state.db();
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let Some(address) = state.config.sbom.license_lookup_url() else {
        return Err(SbomRefusal::LicenseLookupTurnedOff.into());
    };
    if body.packages.is_empty() || body.packages.len() > MAX_LOOKUP_PACKAGES {
        return Err(SbomRefusal::LookupPackageCount.into());
    }
    let ready = load_ready_merge_input(&db, &scheduler, ctx.project.id, release, permit).await?;
    let (_, input, permit) = ready.map_err(SbomRefusal::NotReady)?;
    let public = select_license_lookup_packages(&db, &input);
    let asked: HashSet<String> = body.packages.iter().cloned().collect();
    let to_look_up = write_merged_sbom(input, move |bom| {
        let public = lookup_package_ids(bom, &public);
        let incomplete = bom.packages.iter().filter(|package| {
            let lacks_value = package.license.is_none() || package.creator.is_none();
            lacks_value && asked.contains(&package.id)
        });
        incomplete
            .filter_map(|package| {
                let found = *public.get(&*package.id)?;
                Some((package.id.clone(), found.clone()))
            })
            .collect::<Vec<_>>()
    })
    .await?;
    let (ids, packages): (Vec<String>, Vec<_>) = to_look_up.into_iter().unzip();
    drop(permit);
    let http = &state.admin_configured_endpoint_http_client;
    let records = package_license::look_up(http, &address, &packages).await;
    let found: HashMap<String, _> = ids.into_iter().zip(records).collect();
    let answers = body.packages.into_iter().map(|package| {
        let result = found.get(&package);
        let record = result.and_then(|result| result.as_ref().ok());
        LicenseLookupAnswer {
            license: record.and_then(|record| Some(record.license.as_ref()?.to_string())),
            creator: record.and_then(|record| record.creator.clone()),
            creator_repository: record.and_then(|record| record.creator_repository.clone()),
            retryable: result.is_some_and(Result::is_err),
            package,
        }
    });
    Ok(ok_json(answers.collect()))
}
