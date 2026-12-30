/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};

use gradient_api_types::{AnswerRequest, AnswersRequest, PackageField};
use gradient_sbom::{
    ADDED_INSIDE, ADDED_NOT_DELIVERED, AnswerContent, AnswerField, BillOfMaterials,
    ExtraAnsweredQuestion, InvalidAnswerError, LicenseExpression, LockFilePackage,
    PRODUCT_ANSWER_KEY, PackageFieldOverride, PackageOrFile, contact_from_answer,
    escape_cpe_punctuation, registry_address_from_answer,
};
use gradient_types::version_compare::compare_versions;
use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter,
    QueryOrder, QuerySelect,
};
use serde::Deserialize;
use serde_json::Value;

use super::answer_releases::{UnknownRelease, applies_to_one_release, releases_receiving_answers};
use super::release_values::merge_open_question_versions;
use super::stored_fact_queries::{answer_field, load_effective_answers};
use crate::evaluations::sbom::read_built_answer_entry_points;
use crate::product_releases::of_products;
use crate::products::{LockError, lock_products_by_condition, project_products_task_not_deleting};

const MAX_ANSWERS: usize = 1000;
const MAX_ANSWER_KEY_BYTES: usize = 2600;
const MAX_LINE_CHARS: usize = 1000;
const MAX_TEXT_CHARS: usize = 10_000;
const MAX_SHOWN_CHARS: usize = 200;
const ROWS_PER_INSERT: usize = 1000;

crate::sql! {
    SET_MANY_REPLACED_BY_SQL = "
        UPDATE package_field_override older SET replaced_by = pair.newer
        FROM unnest($1::uuid[], $2::uuid[]) AS pair(older, newer)
        WHERE older.id = pair.older",
        params = [NewUuids(64), NewUuids(64)];
}

#[derive(Debug, thiserror::Error)]
pub enum AnswerSaveRefusal {
    #[error("Send between 1 and {MAX_ANSWERS} answers in one request")]
    AnswerCount,
    #[error("This request has two answers to the same question for {0}")]
    AnsweredTwice(String),
    #[error(
        "The answers for {0} have different values, but all versions of the package share one value."
    )]
    ConflictingAnswerValues(String),
    #[error("The SBOM of this release has no package {0}")]
    PackageNotFound(String),
    #[error("The page is out of date. The question about {0} disappeared. Reload the page.")]
    QuestionNotFound(String),
    #[error(
        "{package} no longer includes the library {library}. Reload the page and pick from the current list."
    )]
    LibraryNotLinked { package: String, library: String },
    #[error("Provide {expected} as the answer for {package}.")]
    WrongValue {
        package: String,
        expected: &'static str,
    },
    #[error("The answer for {0} does not fit its question. Load the page again.")]
    AnswerDoesNotFit(String),
    #[error(
        "{address} is a package registry and not a creator. Enter the person or organization that made {package}."
    )]
    RegistryNotCreator { package: String, address: String },
    #[error("The license \"{license}\" is invalid: {error}")]
    InvalidLicense { license: String, error: String },
    #[error("{0} is not a license of this project. Add it to the licenses of the project first.")]
    UnknownLicenseRef(String),
    #[error("The answer for {0} needs a reason")]
    ReasonRequired(String),
    #[error("The answer for {package} has a text with more than {max} characters")]
    TextTooLong { package: String, max: usize },
    #[error(
        "The reasons for {0} merge into one text with more than {MAX_TEXT_CHARS} characters. Shorten the text."
    )]
    CombinedReasonsTooLong(String),
    #[error(
        "Disallowed characters, such as NUL characters and line breaks, appear in the answer for {0}."
    )]
    ForbiddenCharacter(String),
    #[error("The name of the package {0} is too long to store an answer")]
    PackageNameTooLong(String),
    #[error(
        "Only licenses and additional packages can have answers for the whole product. Change the manufacturer in project settings."
    )]
    NotAnsweredForProduct,
    #[error(
        "The answers for {0} apply to all releases of the project. Do not select other releases for them."
    )]
    AppliesToAllReleases(String),
    #[error("The product has no release {0}")]
    OtherReleaseNotFound(ProductReleaseId),
    #[error("The build of this release has no finished package {0}")]
    PackageNotBuilt(String),
    #[error("Release not found")]
    ReleaseNotFound,
    #[error("Answers not found")]
    AnswersNotFound,
    #[error("These answers were already undone")]
    AlreadyUndone,
    #[error("Other users changed answers for the same packages. Try again.")]
    AnswersChangedConcurrently,
    #[error("This release now shows a newer build. Load the page again before you answer.")]
    BuildChangedAfterLoad,
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl From<UnknownRelease> for AnswerSaveRefusal {
    fn from(UnknownRelease(release): UnknownRelease) -> Self {
        Self::OtherReleaseNotFound(release)
    }
}

#[derive(Debug, Clone)]
pub struct MergedReleaseAnswers {
    pub bom: BillOfMaterials,
    pub answers: Vec<PackageFieldOverride>,
    pub other_release_boms: HashMap<ProductReleaseId, (MProductRelease, BillOfMaterials)>,
}

struct CheckedAnswer {
    package: String,
    answer_key: String,
    field: PackageField,
    question: Option<String>,
    expected_text: Option<String>,
    other_package_questions: Vec<ExtraAnsweredQuestion>,
    value: Value,
    reason: Option<String>,
}

struct ReleaseAnswers {
    release: ProductReleaseId,
    answers: Vec<PackageFieldOverride>,
}

/// Callers need an open transaction. The merge runs before the lock, so answers from other users can arrive in between.
pub async fn save_package_field_overrides_with_expiry<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    release: &MProductRelease,
    merged: &MergedReleaseAnswers,
    user: UserId,
    request: AnswersRequest,
) -> Result<Vec<PackageFieldOverrideId>, AnswerSaveRefusal> {
    if request.answers.is_empty() || request.answers.len() > MAX_ANSWERS {
        return Err(AnswerSaveRefusal::AnswerCount);
    }
    let named = request
        .answers
        .iter()
        .filter_map(named_package)
        .collect::<Vec<_>>();
    let mut products = Condition::any().add(CProduct::Id.eq(release.product));
    if !named.is_empty() {
        products = products.add(project_products_task_not_deleting(project));
    }
    lock_products_by_condition(db, project, products).await?;
    let releases = of_products(db, &[release.product]).await?;
    let current = releases
        .iter()
        .find(|other| other.id == release.id)
        .ok_or(AnswerSaveRefusal::ReleaseNotFound)?;
    if current.evaluation != request.evaluation {
        return Err(AnswerSaveRefusal::BuildChangedAfterLoad);
    }
    let is_unchanged = |merged: &MProductRelease| {
        releases.iter().any(|current| {
            current.id == merged.id
                && current.evaluation == merged.evaluation
                && current.packages == merged.packages
        })
    };
    let mut others = merged.other_release_boms.values();
    if !is_unchanged(release) || !others.all(|(other, _)| is_unchanged(other)) {
        return Err(AnswerSaveRefusal::AnswersChangedConcurrently);
    }
    let answers = load_effective_answers(db, project, release.id).await?;
    let custom_licenses = load_license_refs(db, project).await?;

    let mut checked = Vec::with_capacity(request.answers.len());
    let mut asked = HashSet::new();
    let copies = copy_answer_to_other_packages(&merged.bom, release.product, &request.answers);
    for answer in request.answers.into_iter().chain(copies) {
        let place = (
            answer.package.clone(),
            answer.field,
            answer.question.clone(),
        );
        if !asked.insert(place) {
            let package = package_display_text(&answer.package);
            return Err(AnswerSaveRefusal::AnsweredTwice(package));
        }
        checked.push(check_answer_for_save(
            &merged.bom,
            &custom_licenses,
            answer,
        )?);
    }
    if relevant_answers_changed(&merged.answers, &answers, &checked) {
        return Err(AnswerSaveRefusal::AnswersChangedConcurrently);
    }
    if let Some(answer) = find_conflicting_answer(&checked) {
        let package = package_display_text(&answer.package);
        return Err(AnswerSaveRefusal::ConflictingAnswerValues(package));
    }
    let project_wide = checked
        .iter()
        .find(|answer| !answer.applies_to_one_release());
    if let Some(answer) = project_wide.filter(|_| !request.other_release_ids.is_empty()) {
        let package = package_display_text(&answer.package);
        return Err(AnswerSaveRefusal::AppliesToAllReleases(package));
    }

    let answered: HashSet<(String, String)> = checked
        .iter()
        .filter_map(|answer| Some((answer.answer_key.clone(), answer.question.clone()?)))
        .collect();
    for answer in &mut checked {
        let others = &mut answer.other_package_questions;
        others.retain(|other| {
            !answered.contains(&(other.answer_key.clone(), other.question.clone()))
        });
    }

    let receiving = releases_receiving_answers(&releases, release.id, &request.other_release_ids)?;
    let mut targets = vec![ReleaseAnswers {
        release: release.id,
        answers,
    }];
    for other in receiving {
        targets.push(ReleaseAnswers {
            release: other,
            answers: load_effective_answers(db, project, other).await?,
        });
    }

    let mut stored = HashSet::new();
    let mut to_store = Vec::new();
    let mut reasons = join_reasons_by_question(&checked)?;
    for answer in &checked {
        let place = answer.question_and_text();
        if stored.insert(place) {
            to_store.push((answer, reasons.remove(&place)));
        }
    }

    let group = Uuid::now_v7();
    let mut rows = Vec::new();
    let (mut older, mut newer) = (Vec::new(), Vec::new());
    let mut new_contents: HashMap<ContentsPlace, Uuid> = HashMap::new();
    for (answer, reason) in to_store {
        let targets = if answer.applies_to_one_release() {
            &mut targets[..]
        } else {
            &mut targets[..1]
        };
        for target in targets {
            let (expected_text, stored_answer) =
                match_text_and_replaced_answer_id(merged, target, answer);
            let saved_before = answer.contents_place();
            let saved_before = saved_before.and_then(|place| new_contents.get(&place).copied());
            let replaced = saved_before.or(stored_answer);
            let row = MPackageFieldOverride {
                id: PackageFieldOverrideId::now_v7(),
                project,
                release: answer.applies_to_one_release().then_some(target.release),
                answer_key: answer.answer_key.clone(),
                field: answer.field,
                question: answer.question.clone(),
                expected_text: expected_text.clone(),
                other_package_questions: serde_json::to_value(&answer.other_package_questions)
                    .map_err(|error| DbErr::Json(error.to_string()))?,
                value: answer.value.clone(),
                reason: reason.clone(),
                answer_group_id: group,
                replaced_by: None,
                created_at: now(),
                created_by: Some(user),
                undone_at: None,
                undone_by: None,
            };
            let id = row.id;
            if let Some(replaced) = replaced {
                older.push(replaced);
                newer.push(id.into_inner());
                target.answers.retain(|answer| answer.answer_id != replaced);
            }
            if let Some(place) = answer.contents_place() {
                new_contents.insert(place, id.into_inner());
            }
            target.answers.push(answer.as_override(id, expected_text));
            rows.push(row);
        }
    }
    let saved = rows.iter().map(|row| row.id).collect();
    let rows = rows.into_iter().map(IntoActiveModel::into_active_model);
    crate::chunked::insert_in_chunks(db, rows.collect(), ROWS_PER_INSERT, None).await?;
    if !older.is_empty() {
        let statement = SET_MANY_REPLACED_BY_SQL.bind([older.into(), newer.into()]);
        db.execute_raw(statement).await?;
    }
    if !named.is_empty() {
        let built = match release.evaluation {
            Some(build) => read_built_answer_entry_points(db, build).await?,
            None => HashMap::new(),
        };
        if let Some(missing) = named.iter().find(|name| !built.contains_key(*name)) {
            return Err(AnswerSaveRefusal::PackageNotBuilt(shown(missing)));
        }
    }
    Ok(saved)
}

pub fn named_package(answer: &AnswerRequest) -> Option<String> {
    if answer.field != PackageField::Contents {
        return None;
    }
    match AnswerContent::from_json(&answer.value)? {
        AnswerContent::Package(name) => Some(name),
        _ => None,
    }
}

/// Answers that others saved later stay in effect. Returns the releases whose values can change.
pub async fn undo_answer_group<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    release: &MProductRelease,
    evaluation: Option<EvaluationId>,
    group: Uuid,
    user: UserId,
) -> Result<Vec<MProductRelease>, AnswerSaveRefusal> {
    let group_rows =
        || EPackageFieldOverride::find().filter(CPackageFieldOverride::AnswerGroupId.eq(group));
    let releases_of_group: Vec<Option<ProductReleaseId>> = group_rows()
        .select_only()
        .column(CPackageFieldOverride::Release)
        .distinct()
        .into_tuple()
        .all(db)
        .await?;
    let releases_of_group: BTreeSet<ProductReleaseId> =
        releases_of_group.into_iter().flatten().collect();
    let products_of_group = Query::select()
        .column(CProductRelease::Product)
        .from(gradient_entity::product_release::Entity)
        .and_where(CProductRelease::Id.is_in(releases_of_group.iter().copied()))
        .to_owned();
    let of_group = Condition::all()
        .add(CProduct::Id.in_subquery(products_of_group))
        .add(project_products_task_not_deleting(project));
    let products = Condition::any()
        .add(CProduct::Id.eq(release.product))
        .add(of_group);
    let products = lock_products_by_condition(db, project, products).await?;
    let mut affected = EProductRelease::find()
        .filter(CProductRelease::Id.is_in(releases_of_group))
        .filter(CProductRelease::Product.is_in(products.iter().map(|product| product.id)))
        .all(db)
        .await?;
    let current = crate::lookup::by_id::<EProductRelease, _>(db, release.id).await?;
    let current = current.ok_or(AnswerSaveRefusal::ReleaseNotFound)?;
    if current.evaluation != evaluation {
        return Err(AnswerSaveRefusal::BuildChangedAfterLoad);
    }

    let rows = group_rows()
        .filter(CPackageFieldOverride::Project.eq(project))
        .order_by_asc(CPackageFieldOverride::Id)
        .all(db)
        .await?;
    let of_product = |id: ProductReleaseId| {
        affected
            .iter()
            .any(|other| other.id == id && other.product == release.product)
    };
    if !rows.iter().any(|row| row.release.is_none_or(of_product)) {
        return Err(AnswerSaveRefusal::AnswersNotFound);
    }
    let undone: Vec<PackageFieldOverrideId> = rows
        .iter()
        .filter(|row| row.undone_at.is_none())
        .map(|row| row.id)
        .collect();
    if undone.is_empty() {
        return Err(AnswerSaveRefusal::AlreadyUndone);
    }
    EPackageFieldOverride::update_many()
        .col_expr(CPackageFieldOverride::UndoneAt, Expr::value(now()))
        .col_expr(CPackageFieldOverride::UndoneBy, Expr::value(user))
        .filter(CPackageFieldOverride::Id.is_in(undone.iter().copied()))
        .exec(db)
        .await?;
    relink_replaced_answers(db, undone).await?;
    if !affected.iter().any(|other| other.id == release.id) {
        affected.push(release.clone());
    }
    Ok(affected)
}

async fn relink_replaced_answers<C: ConnectionTrait>(
    db: &C,
    undone: Vec<PackageFieldOverrideId>,
) -> Result<(), DbErr> {
    let before = EPackageFieldOverride::find()
        .filter(CPackageFieldOverride::ReplacedBy.is_in(undone.iter().copied()))
        .filter(CPackageFieldOverride::UndoneAt.is_null())
        .all(db)
        .await?;
    for older in before {
        let mut next = older.replaced_by;
        let mut later = None;
        while let Some(id) = next {
            let Some(row) = crate::lookup::by_id::<EPackageFieldOverride, _>(db, id).await? else {
                break;
            };
            if row.undone_at.is_none() {
                later = Some(row.id);
                break;
            }
            next = row.replaced_by;
        }
        if let Some(later) = later {
            set_replaced_by(db, &[older.id], later).await?;
        }
    }
    Ok(())
}

async fn set_replaced_by<C: ConnectionTrait>(
    db: &C,
    older: &[PackageFieldOverrideId],
    newer: PackageFieldOverrideId,
) -> Result<(), DbErr> {
    EPackageFieldOverride::update_many()
        .col_expr(CPackageFieldOverride::ReplacedBy, Expr::value(newer))
        .filter(CPackageFieldOverride::Id.is_in(older.iter().copied()))
        .exec(db)
        .await?;
    Ok(())
}

async fn load_license_refs<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<HashSet<String>, DbErr> {
    let references: Vec<String> = ECustomLicense::find()
        .select_only()
        .column(CCustomLicense::LicenseRef)
        .filter(CCustomLicense::Project.eq(project))
        .into_tuple()
        .all(db)
        .await?;
    Ok(references.into_iter().collect())
}

fn relevant_answers_changed(
    used: &[PackageFieldOverride],
    current: &[PackageFieldOverride],
    checked: &[CheckedAnswer],
) -> bool {
    let keys: HashSet<&str> = checked.iter().map(|answer| &*answer.answer_key).collect();
    let has_contents = checked
        .iter()
        .any(|answer| answer.field == PackageField::Contents);
    let relevant = |answers: &[PackageFieldOverride]| -> HashSet<Uuid> {
        answers
            .iter()
            .filter(|answer| {
                keys.contains(&*answer.answer_key)
                    || has_contents && answer.field == AnswerField::Contents
            })
            .map(|answer| answer.answer_id)
            .collect()
    };
    relevant(used) != relevant(current)
}

fn find_conflicting_answer(checked: &[CheckedAnswer]) -> Option<&CheckedAnswer> {
    let mut earlier: HashMap<_, Vec<&CheckedAnswer>> = HashMap::new();
    checked.iter().find(|answer| {
        let same_question = earlier.entry(answer.question_group_key()).or_default();
        let is_conflict = same_question.iter().any(|other| {
            let texts = [&answer.expected_text, &other.expected_text];
            let one_applies_to_all_versions =
                answer.field != PackageField::Contents && texts.iter().any(|text| text.is_none());
            other.value != answer.value && (texts[0] == texts[1] || one_applies_to_all_versions)
        });
        same_question.push(answer);
        is_conflict
    })
}

type QuestionAndText<'a> = ((&'a str, PackageField, Option<&'a str>), Option<&'a str>);

fn join_reasons_by_question(
    checked: &[CheckedAnswer],
) -> Result<HashMap<QuestionAndText<'_>, String>, AnswerSaveRefusal> {
    let mut reasons: HashMap<_, (&str, Vec<&str>)> = HashMap::new();
    for answer in checked {
        let Some(reason) = answer.reason.as_deref().filter(|text| !text.is_empty()) else {
            continue;
        };
        let same_question = reasons.entry(answer.question_and_text());
        let (_, texts) = same_question.or_insert((&answer.package, Vec::new()));
        if !texts.contains(&reason) {
            texts.push(reason);
        }
    }
    let joined = reasons.into_iter().map(|(place, (package, texts))| {
        let text = texts.join("\n");
        if text.chars().count() > MAX_TEXT_CHARS {
            let package = package_display_text(package);
            return Err(AnswerSaveRefusal::CombinedReasonsTooLong(package));
        }
        Ok((place, text))
    });
    joined.collect()
}

fn match_text_and_replaced_answer_id(
    merged: &MergedReleaseAnswers,
    target: &ReleaseAnswers,
    answer: &CheckedAnswer,
) -> (Option<String>, Option<Uuid>) {
    let (field, question) = (answer_field(answer.field), answer.question.as_deref());
    let other = merged
        .other_release_boms
        .get(&target.release)
        .filter(|_| field == AnswerField::AddedPackages && question == Some(ADDED_INSIDE))
        .and_then(|(_, bom)| Some((bom, find_package_for_answer_key(bom, answer)?)));
    let of_other = other.and_then(|(bom, package)| {
        let text = bom.answer_expected_text(&package.id, field, question, &answer.value);
        Some((bom, &package.id, text.ok()?))
    });
    let (bom, package, text) = of_other.unwrap_or_else(|| {
        let text = answer.expected_text.clone();
        (&merged.bom, &answer.package, text)
    });
    let replaced = bom.current_answer_id(&target.answers, package, field, question);
    (text, replaced)
}

fn find_package_for_answer_key<'a>(
    bom: &'a BillOfMaterials,
    answer: &CheckedAnswer,
) -> Option<&'a PackageOrFile> {
    let versions = || {
        let packages = bom.packages.iter();
        packages.filter(|package| package.answer_key == answer.answer_key)
    };
    let version = |package: &'a PackageOrFile| {
        let version = package.version.as_ref();
        version.map_or("", |version| version.value.as_str())
    };
    versions()
        .find(|package| package.current_texts.version == answer.expected_text)
        .or_else(|| versions().max_by(|a, b| compare_versions(version(a), version(b))))
}

type ContentsPlace = (String, Option<String>, Option<String>);

impl CheckedAnswer {
    fn applies_to_one_release(&self) -> bool {
        applies_to_one_release(&self.answer_key, self.field)
    }

    fn contents_place(&self) -> Option<ContentsPlace> {
        (self.field == PackageField::Contents).then(|| {
            (
                self.answer_key.clone(),
                self.question.clone(),
                self.expected_text.clone(),
            )
        })
    }

    fn question_group_key(&self) -> (&str, PackageField, Option<&str>) {
        (&self.answer_key, self.field, self.question.as_deref())
    }

    fn question_and_text(&self) -> QuestionAndText<'_> {
        (self.question_group_key(), self.expected_text.as_deref())
    }

    fn as_override(
        &self,
        id: PackageFieldOverrideId,
        expected_text: Option<String>,
    ) -> PackageFieldOverride {
        PackageFieldOverride {
            answer_id: id.into_inner(),
            answer_key: self.answer_key.clone(),
            field: answer_field(self.field),
            question: self.question.clone(),
            expected_text,
            other_package_questions: self.other_package_questions.clone(),
            value: self.value.clone(),
            reason: None,
            user: None,
        }
    }
}

fn copy_answer_to_other_packages(
    bom: &BillOfMaterials,
    product: ProductId,
    answers: &[AnswerRequest],
) -> Vec<AnswerRequest> {
    let is_shared = |field| matches!(field, PackageField::License | PackageField::Creator);
    if !answers.iter().any(|answer| is_shared(answer.field)) {
        return Vec::new();
    }
    let answer_keys: HashMap<&str, &str> = (bom.packages.iter())
        .map(|package| (package.id.as_str(), package.answer_key.as_str()))
        .collect();
    let sent: HashMap<(&str, PackageField), &Value> = (answers.iter())
        .filter_map(|answer| {
            let key = answer_keys.get(answer.package.as_str())?;
            Some(((*key, answer.field), &answer.value))
        })
        .collect();
    let answer_by_package: HashMap<(&str, PackageField), &AnswerRequest> = (answers.iter())
        .map(|answer| ((answer.package.as_str(), answer.field), answer))
        .collect();
    let questions = merge_open_question_versions(bom, product);
    let mut copies = Vec::new();
    for open in &questions {
        let asked = open.asked_package_ids();
        let mut answered = asked.filter_map(|package| {
            let mut fields = [PackageField::License, PackageField::Creator].into_iter();
            let field = fields.find(|field| answer_field(*field) == open.field)?;
            answer_by_package.get(&(package, field)).copied()
        });
        let Some(answer) = answered.next() else {
            continue;
        };
        if answered.any(|other| other.value != answer.value) {
            continue;
        }
        copies.extend(open.asked_package_ids().filter_map(|other| {
            let key = answer_keys.get(other).copied().unwrap_or_default();
            let is_sent = answer_by_package.contains_key(&(other, answer.field));
            let is_same_value =
                (sent.get(&(key, answer.field))).is_none_or(|value| **value == answer.value);
            (!is_sent && is_same_value).then(|| AnswerRequest {
                package: other.to_owned(),
                ..answer.clone()
            })
        }));
    }
    copies
}

fn check_answer_for_save(
    bom: &BillOfMaterials,
    custom_licenses: &HashSet<String>,
    answer: AnswerRequest,
) -> Result<CheckedAnswer, AnswerSaveRefusal> {
    let AnswerRequest {
        package,
        field,
        question,
        value,
        reason,
    } = answer;
    let answer_key = if package == PRODUCT_ANSWER_KEY {
        if !matches!(field, PackageField::License | PackageField::AddedPackages) {
            return Err(AnswerSaveRefusal::NotAnsweredForProduct);
        }
        PRODUCT_ANSWER_KEY
    } else {
        let mut packages = bom.packages.iter();
        let known = packages.find(|known| known.id == package);
        &known
            .ok_or_else(|| AnswerSaveRefusal::PackageNotFound(package_display_text(&package)))?
            .answer_key
    };
    if answer_key.len() > MAX_ANSWER_KEY_BYTES {
        return Err(AnswerSaveRefusal::PackageNameTooLong(package_display_text(
            &package,
        )));
    }
    let has_question = match (field, question.as_deref()) {
        (PackageField::Contents, question) => question.is_some(),
        (PackageField::AddedPackages, question) => {
            matches!(question, Some(ADDED_INSIDE | ADDED_NOT_DELIVERED))
        }
        (_, question) => question.is_none(),
    };
    if !has_question {
        return Err(AnswerSaveRefusal::QuestionNotFound(package_display_text(
            &package,
        )));
    }
    let value = clean_field_answer(&package, field, value, custom_licenses)?;
    let reason = reason
        .map(|reason| reason.trim().to_owned())
        .filter(|reason| !reason.is_empty());
    if let Some(reason) = &reason {
        reject_nul_and_long_text(&package, reason, MAX_TEXT_CHARS)?;
    }
    let needs_reason = field == PackageField::Included || value == "lists_no_packages";
    if needs_reason && reason.is_none() {
        return Err(AnswerSaveRefusal::ReasonRequired(package_display_text(
            &package,
        )));
    }
    let expected_text = bom
        .answer_expected_text(&package, answer_field(field), question.as_deref(), &value)
        .map_err(|error| match error {
            InvalidAnswerError::PackageNotInBillOfMaterials => {
                AnswerSaveRefusal::PackageNotFound(package_display_text(&package))
            }
            InvalidAnswerError::PackageHasNoQuestion => {
                AnswerSaveRefusal::QuestionNotFound(package_display_text(&package))
            }
            InvalidAnswerError::LibraryNotLinked(library) => AnswerSaveRefusal::LibraryNotLinked {
                package: package_display_text(&package),
                library: shown(&library),
            },
            InvalidAnswerError::AnswerValueUnreadable => {
                wrong_value(&package, expected_value(field))
            }
            InvalidAnswerError::AnswerKindMismatch => {
                AnswerSaveRefusal::AnswerDoesNotFit(package_display_text(&package))
            }
        })?;
    let other_package_questions = match (field, question.as_deref()) {
        (PackageField::Contents, Some(question)) => {
            bom.other_packages_with_same_answer(&package, question, &value)
        }
        _ => Vec::new(),
    };
    Ok(CheckedAnswer {
        other_package_questions,
        answer_key: answer_key.to_owned(),
        package,
        field,
        question,
        expected_text,
        value,
        reason,
    })
}

fn clean_field_answer(
    package: &str,
    field: PackageField,
    value: Value,
    custom_licenses: &HashSet<String>,
) -> Result<Value, AnswerSaveRefusal> {
    let refused = || wrong_value(package, expected_value(field));
    let line = |value: &Value| {
        let text = value.as_str().map(str::trim);
        let text = text.filter(|text| !text.is_empty()).ok_or_else(refused)?;
        if text.contains(char::is_control) {
            return Err(AnswerSaveRefusal::ForbiddenCharacter(package_display_text(
                package,
            )));
        }
        reject_nul_and_long_text(package, text, MAX_LINE_CHARS)?;
        Ok(Value::from(text))
    };
    match field {
        PackageField::Version if value.is_null() => Ok(value),
        PackageField::Name
        | PackageField::Version
        | PackageField::Purl
        | PackageField::SourceUrl => line(&value),
        PackageField::Cpe => {
            let cpe = line(&value)?;
            let cpe = cpe.as_str().and_then(escape_cpe_punctuation);
            cpe.map(Value::from).ok_or_else(refused)
        }
        PackageField::License | PackageField::DeclaredLicense => {
            let text = value.as_str().map(str::trim).ok_or_else(refused)?;
            reject_nul_and_long_text(package, text, MAX_TEXT_CHARS)?;
            check_license(text, custom_licenses).map(Value::from)
        }
        PackageField::Creator => {
            reject_nul_and_long_texts(package, &value, MAX_LINE_CHARS)?;
            refuse_registry_address(package_display_text(package), &value)?;
            contact_from_answer(&value).ok_or_else(refused)?;
            Ok(value)
        }
        PackageField::Included if value == false => Ok(value),
        PackageField::Included => Err(refused()),
        PackageField::Contents => {
            let Some(content) = AnswerContent::from_json(&value) else {
                reject_nul_and_long_texts(package, &value, MAX_TEXT_CHARS)?;
                return Err(refused());
            };
            match &content {
                AnswerContent::UploadedSbom(_) => {
                    reject_nul_and_long_texts(package, &value, usize::MAX)?;
                }
                AnswerContent::Packages(packages) => {
                    reject_nul_and_long_texts(package, &value, MAX_TEXT_CHARS)?;
                    check_typed_packages(packages, custom_licenses)?;
                }
                _ => reject_nul_and_long_texts(package, &value, MAX_TEXT_CHARS)?,
            }
            Ok(value)
        }
        PackageField::AddedPackages => {
            reject_nul_and_long_texts(package, &value, MAX_TEXT_CHARS)?;
            let packages = Vec::<LockFilePackage>::deserialize(&value).map_err(|_| refused())?;
            check_typed_packages(&packages, custom_licenses)?;
            Ok(value)
        }
    }
}

fn check_typed_packages(
    packages: &[LockFilePackage],
    custom_licenses: &HashSet<String>,
) -> Result<(), AnswerSaveRefusal> {
    for package in packages {
        let name = || shown(&package.name);
        let wrong_value = |field| AnswerSaveRefusal::WrongValue {
            package: name(),
            expected: expected_value(field),
        };
        for license in [&package.license, &package.declared_license]
            .into_iter()
            .flatten()
        {
            check_license(license, custom_licenses)?;
        }
        if let Some(author) = package.author.as_deref().map(Value::from) {
            refuse_registry_address(name(), &author)?;
            contact_from_answer(&author).ok_or_else(|| wrong_value(PackageField::Creator))?;
        }
        if let Some(cpe) = &package.cpe
            && escape_cpe_punctuation(cpe).is_none()
        {
            return Err(wrong_value(PackageField::Cpe));
        }
    }
    Ok(())
}

fn refuse_registry_address(package: String, creator: &Value) -> Result<(), AnswerSaveRefusal> {
    match registry_address_from_answer(creator) {
        Some(address) => Err(AnswerSaveRefusal::RegistryNotCreator {
            package,
            address: shown(&address),
        }),
        None => Ok(()),
    }
}

pub fn check_license(
    text: &str,
    custom_licenses: &HashSet<String>,
) -> Result<String, AnswerSaveRefusal> {
    let expression: LicenseExpression =
        text.parse()
            .map_err(|error| AnswerSaveRefusal::InvalidLicense {
                license: shown(text),
                error,
            })?;
    match expression
        .custom_license_ids_without_text(&|id| custom_licenses.contains(id))
        .first()
    {
        Some(id) => Err(AnswerSaveRefusal::UnknownLicenseRef(shown(id))),
        None => Ok(expression.to_string()),
    }
}

fn reject_nul_and_long_texts(
    package: &str,
    value: &Value,
    max: usize,
) -> Result<(), AnswerSaveRefusal> {
    match value {
        Value::String(text) => reject_nul_and_long_text(package, text, max),
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| reject_nul_and_long_texts(package, item, max)),
        Value::Object(fields) => fields.iter().try_for_each(|(name, value)| {
            reject_nul_and_long_text(package, name, max)?;
            reject_nul_and_long_texts(package, value, max)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}

fn reject_nul_and_long_text(
    package: &str,
    text: &str,
    max: usize,
) -> Result<(), AnswerSaveRefusal> {
    if text.contains('\0') {
        return Err(AnswerSaveRefusal::ForbiddenCharacter(package_display_text(
            package,
        )));
    }
    if text.len() > max && text.chars().count() > max {
        return Err(AnswerSaveRefusal::TextTooLong {
            package: package_display_text(package),
            max,
        });
    }
    Ok(())
}

fn wrong_value(package: &str, expected: &'static str) -> AnswerSaveRefusal {
    AnswerSaveRefusal::WrongValue {
        package: package_display_text(package),
        expected,
    }
}

fn expected_value(field: PackageField) -> &'static str {
    match field {
        PackageField::Name => "a name",
        PackageField::License | PackageField::DeclaredLicense => "an SPDX license expression",
        PackageField::Creator => "a creator with an email address or a web address",
        PackageField::Version => "a version, or null for a package without a version",
        PackageField::Purl => "a package URL that starts with pkg:",
        PackageField::Cpe => {
            "a complete CPE name such as cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*"
        }
        PackageField::SourceUrl => "a download address",
        PackageField::Contents => "a list of named packages or one of the other listed answers",
        PackageField::Included => "false",
        PackageField::AddedPackages => "a list of packages with names",
    }
}

fn package_display_text(package: &str) -> String {
    let name_and_version = package.split_once(':').map_or(package, |(_, rest)| rest);
    let split = name_and_version.rsplit_once('@');
    match split.filter(|(name, _)| !name.is_empty()) {
        Some((name, version)) => shown(&format!("{name} {version}")),
        None => shown(name_and_version),
    }
}

fn shown(text: &str) -> String {
    let text = text.chars().filter(|character| !character.is_control());
    text.take(MAX_SHOWN_CHARS).collect()
}
