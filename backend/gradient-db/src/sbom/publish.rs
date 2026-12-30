/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::released_sbom::{ReleaseAttachmentStatus, ReleasedSbomListRow};
use gradient_types::version_compare::compare_release_versions;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::prelude::Expr;
use sea_orm::sea_query::{LockType, Query, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr,
    EntityTrait, FromQueryResult, IntoActiveModel, JoinType, QueryFilter, QueryOrder, QuerySelect,
    QueryTrait, RelationTrait,
};

use super::release_values::hash_release_dependencies;
use crate::deliveries::release_sbom::enqueue_upload_release_sboms;
use crate::product_releases::{
    LOCK_READER_TIMED_OUT, latest_released_sbom_number_and_date, of_products,
};
use crate::products::{LockError, lock_products_by_condition};

crate::sql! {
    CUSTOMER_PAGE_RELEASES =
        "WITH visible AS (SELECT r.id, r.version, r.created_at FROM product_release r \
             WHERE r.product = $1 AND r.version IS NOT NULL AND r.unlisted_reason IS NULL \
               AND EXISTS (SELECT 1 FROM released_sbom s WHERE s.release = r.id)) \
         SELECT v.id, v.version, s.document_version, s.published_at, s.complete, \
                s.open_questions, s.unknown_dependency_package_count, s.reason, \
                s.cyclonedx_signature, s.spdx_signature, s.public_key \
         FROM visible v CROSS JOIN LATERAL ( \
             SELECT * FROM released_sbom newest WHERE newest.release = v.id \
             ORDER BY newest.document_version DESC LIMIT 1) s \
         WHERE $2::uuid IS NULL OR (v.created_at, v.id) < \
             (SELECT last.created_at, last.id FROM product_release last \
              WHERE last.id = $2::uuid AND last.product = $1) \
         ORDER BY v.created_at DESC, v.id DESC LIMIT $3",
        params = [NewUuid, NewUuid, Int(11)];

    TAGGED_SBOM_UPLOAD_RELEASES =
        "WITH newest AS (SELECT DISTINCT ON (s.release) s.id, s.release, \
                 s.build_git_tag_name IS NOT NULL AND p.attach_to_git_host_release AS attaches \
             FROM released_sbom s \
             JOIN product_release r ON r.id = s.release JOIN product p ON p.id = r.product \
             WHERE s.release = ANY($1::uuid[]) \
             ORDER BY s.release, s.document_version DESC) \
         UPDATE released_sbom s SET \
             attachment_status = CASE WHEN s.id = newest.id AND newest.attaches THEN $2::smallint END, \
             attachment_message = NULL, attachment_url = NULL \
         FROM newest WHERE s.release = newest.release \
           AND (s.id = newest.id AND newest.attaches OR s.attachment_status = $2::smallint) \
         RETURNING s.id = newest.id AND newest.attaches AS is_queued, s.release",
        params = [NewUuids(1), Int(0)];

    UPDATE_RELEASE_UPLOAD_IF_CHANGED =
        "UPDATE released_sbom s SET attachment_status = $2::smallint, attachment_message = $3::text, attachment_url = $4::text \
         WHERE s.id = $1 AND (s.attachment_status, s.attachment_message, s.attachment_url) \
               IS DISTINCT FROM ($2::smallint, $3::text, $4::text) \
           AND NOT EXISTS (SELECT 1 FROM released_sbom newer \
               WHERE newer.release = s.release AND newer.document_version > s.document_version)",
        params = [NewUuid, Int(2), Text(""), Text("https://git.example.com/")];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SbomFileFormat {
    Cyclonedx,
    Spdx,
}

impl SbomFileFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Cyclonedx => "application/vnd.cyclonedx+json",
            Self::Spdx => "application/ld+json",
        }
    }

    pub fn safe_download_file_name(self, product: &str, version: &str) -> String {
        let extension = match self {
            Self::Cyclonedx => "cdx.json",
            Self::Spdx => "spdx.json",
        };
        let is_safe = |character: char| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '~' | '-')
        };
        format!("{product}-{version}.{extension}")
            .replace(|character: char| !is_safe(character), "-")
    }
}

pub async fn lock_project_product_release_rows(
    tx: &DatabaseTransaction,
    project: ProjectId,
    release: ProductReleaseId,
) -> Result<Option<(MProduct, MProductRelease)>, LockError> {
    let product = Query::select()
        .column(CProductRelease::Product)
        .from(gradient_entity::product_release::Entity)
        .and_where(CProductRelease::Id.eq(release))
        .to_owned();
    let products = lock_products_by_condition(tx, project, CProduct::Id.in_subquery(product));
    let product = products.await?.into_iter().next();
    let release = EProductRelease::find_by_id(release)
        .lock(LockType::NoKeyUpdate)
        .one(tx)
        .await?;
    Ok(product.zip(release))
}

pub async fn store_published_sbom(
    tx: &DatabaseTransaction,
    release: &MProductRelease,
    sbom: MReleasedSbom,
    open_question_keys: Vec<String>,
    all_packages_known: bool,
    lock_reader_timed_out: bool,
) -> Result<(), DbErr> {
    EReleasedSbom::insert(sbom.into_active_model())
        .exec_without_returning(tx)
        .await?;
    let hashes = hash_release_dependencies(tx, std::slice::from_ref(release)).await?;
    let numbers_key = match lock_reader_timed_out {
        true => Some(LOCK_READER_TIMED_OUT.to_owned()),
        false => hashes.into_values().next(),
    };
    AProductRelease {
        id: Set(release.id),
        open_question_keys: Set(Some(open_question_keys)),
        all_packages_known: Set(Some(all_packages_known)),
        changed_since_published: Set(Some(false)),
        numbers_key: Set(numbers_key),
        ..Default::default()
    }
    .update(tx)
    .await?;
    Ok(())
}

pub async fn load_newest_published_sbom<C: ConnectionTrait>(
    db: &C,
    release: ProductReleaseId,
) -> Result<Option<MReleasedSbom>, DbErr> {
    EReleasedSbom::find()
        .filter(CReleasedSbom::Release.eq(release))
        .order_by_desc(CReleasedSbom::DocumentVersion)
        .one(db)
        .await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastPublishedSbom {
    pub release: ProductReleaseId,
    pub version: String,
    pub document_version: i32,
}

pub async fn find_previous_published_sbom<C: ConnectionTrait>(
    db: &C,
    release: &MProductRelease,
) -> Result<Option<LastPublishedSbom>, DbErr> {
    let releases = of_products(db, &[release.product]).await?;
    let ids: Vec<ProductReleaseId> = releases.iter().map(|release| release.id).collect();
    let published = latest_released_sbom_number_and_date(db, &ids).await?;
    let with_sbom = || {
        releases.iter().filter_map(|other| {
            let newest = published.get(&other.id)?;
            Some((other.version.as_deref()?, newest))
        })
    };
    let is_lower = |version: &str| {
        let own = release.version.as_deref();
        own.is_none_or(|own| compare_release_versions(version, own).is_lt())
    };
    let newest = with_sbom()
        .find(|(_, newest)| newest.release == release.id)
        .or_else(|| {
            with_sbom()
                .filter(|(version, _)| is_lower(version))
                .max_by(|(a, _), (b, _)| compare_release_versions(a, b))
        });
    Ok(newest.map(|(version, newest)| LastPublishedSbom {
        release: newest.release,
        version: version.to_owned(),
        document_version: newest.document_version,
    }))
}

pub async fn load_compressed_cyclonedx<C: ConnectionTrait>(
    db: &C,
    sbom: &LastPublishedSbom,
) -> Result<Option<Vec<u8>>, DbErr> {
    EReleasedSbom::find()
        .filter(CReleasedSbom::Release.eq(sbom.release))
        .filter(CReleasedSbom::DocumentVersion.eq(sbom.document_version))
        .select_only()
        .column(CReleasedSbom::Cyclonedx)
        .into_tuple()
        .one(db)
        .await
}

pub async fn load_sbom_archive<C: ConnectionTrait>(
    db: &C,
    sbom: ReleasedSbomId,
    format: SbomFileFormat,
) -> Result<Option<Vec<u8>>, DbErr> {
    let column = match format {
        SbomFileFormat::Cyclonedx => CReleasedSbom::Cyclonedx,
        SbomFileFormat::Spdx => CReleasedSbom::Spdx,
    };
    EReleasedSbom::find_by_id(sbom)
        .select_only()
        .column(column)
        .into_tuple()
        .one(db)
        .await
}

pub async fn unsigned_sbom_ids<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<ReleasedSbomId>, DbErr> {
    EReleasedSbom::find()
        .select_only()
        .column(CReleasedSbom::Id)
        .join(
            JoinType::InnerJoin,
            gradient_entity::released_sbom::Relation::Release.def(),
        )
        .join(
            JoinType::InnerJoin,
            gradient_entity::product_release::Relation::Product.def(),
        )
        .join(
            JoinType::InnerJoin,
            gradient_entity::product::Relation::Task.def(),
        )
        .filter(CTask::Project.eq(project))
        .filter(CReleasedSbom::PublicKey.is_null())
        .order_by_asc(CReleasedSbom::Id)
        .into_tuple()
        .all(db)
        .await
}

async fn lock_product_release_rows(
    tx: &DatabaseTransaction,
    filter: impl Into<Condition>,
) -> Result<(), DbErr> {
    let locked = EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(filter)
        .order_by_asc(CProductRelease::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple::<ProductReleaseId>();
    locked.all(tx).await?;
    Ok(())
}

fn release_condition_for_sbom(sbom: ReleasedSbomId) -> SimpleExpr {
    let release = EReleasedSbom::find_by_id(sbom)
        .select_only()
        .column(CReleasedSbom::Release);
    CProductRelease::Id.in_subquery(release.into_query())
}

pub async fn write_published_sbom_signature(
    tx: &DatabaseTransaction,
    sbom: ReleasedSbomId,
    [cyclonedx, spdx]: [String; 2],
    public_key: &str,
) -> Result<bool, DbErr> {
    lock_product_release_rows(tx, release_condition_for_sbom(sbom)).await?;
    let written = EReleasedSbom::update_many()
        .col_expr(CReleasedSbom::CyclonedxSignature, Expr::value(cyclonedx))
        .col_expr(CReleasedSbom::SpdxSignature, Expr::value(spdx))
        .col_expr(CReleasedSbom::PublicKey, Expr::value(public_key))
        .filter(CReleasedSbom::Id.eq(sbom))
        .filter(CReleasedSbom::PublicKey.is_null())
        .exec(tx)
        .await?;
    Ok(written.rows_affected > 0)
}

pub async fn tag_published_sboms(
    tx: &DatabaseTransaction,
    releases: &[ProductReleaseId],
    tag: &str,
    commit_hash: &[u8],
) -> Result<Vec<ProductReleaseId>, DbErr> {
    let untagged = Condition::all()
        .add(CReleasedSbom::Release.is_in(releases.iter().copied()))
        .add(CReleasedSbom::BuildGitTagName.is_null())
        .add(CReleasedSbom::CommitHash.eq(commit_hash));
    let newly_tagged = EReleasedSbom::find()
        .select_only()
        .column(CReleasedSbom::Release)
        .distinct()
        .filter(untagged.clone())
        .into_tuple()
        .all(tx)
        .await?;
    EReleasedSbom::update_many()
        .col_expr(CReleasedSbom::BuildGitTagName, Expr::value(tag))
        .filter(untagged)
        .exec(tx)
        .await?;
    Ok(newly_tagged)
}

pub async fn newest_sbom_has_tag<C: ConnectionTrait>(
    db: &C,
    release: ProductReleaseId,
    tag: &str,
) -> Result<bool, DbErr> {
    let newest = find_published_sbom(db, CReleasedSbom::Release.eq(release), None).await?;
    Ok(newest.is_some_and(|sbom| sbom.build_git_tag_name.as_deref() == Some(tag)))
}

/// Determine which published SBOM for each release to queue for upload. All other SBOMs for that release lose status `Waiting`. Call this before other deliveries enter the queue in the same transaction. Outcomes lock rows of this type first, so a different order can deadlock.
pub async fn queue_tagged_sbom_uploads(
    tx: &DatabaseTransaction,
    project: ProjectId,
    releases: &[ProductReleaseId],
) -> Result<Vec<ProductReleaseId>, DbErr> {
    if releases.is_empty() {
        return Ok(Vec::new());
    }
    lock_product_release_rows(tx, CProductRelease::Id.is_in(releases.iter().copied())).await?;
    let ids: Vec<sea_orm::prelude::Uuid> = releases.iter().map(|id| id.into_inner()).collect();
    let waiting = i16::from(ReleaseAttachmentStatus::Waiting);
    let query = TAGGED_SBOM_UPLOAD_RELEASES.bind([ids.into(), waiting.into()]);
    let mut queued = Vec::new();
    for row in tx.query_all_raw(query).await? {
        if row.try_get("", "is_queued")? {
            queued.push(ProductReleaseId::new(row.try_get("", "release")?));
        }
    }
    enqueue_upload_release_sboms(tx, project, &queued).await?;
    Ok(queued)
}

pub async fn write_published_sbom_attachment_if_changed(
    tx: &DatabaseTransaction,
    sbom: ReleasedSbomId,
    status: Option<ReleaseAttachmentStatus>,
    message: Option<String>,
    url: Option<String>,
) -> Result<bool, DbErr> {
    lock_product_release_rows(tx, release_condition_for_sbom(sbom)).await?;
    let query = UPDATE_RELEASE_UPLOAD_IF_CHANGED.bind([
        sbom.into_inner().into(),
        status.map(i16::from).into(),
        message.into(),
        url.into(),
    ]);
    Ok(tx.execute_raw(query).await?.rows_affected() > 0)
}

#[derive(Clone, Debug, PartialEq, FromQueryResult)]
pub struct CustomerReleaseSbomRow {
    pub id: ProductReleaseId,
    pub version: String,
    pub document_version: i32,
    pub published_at: chrono::NaiveDateTime,
    pub complete: bool,
    pub open_questions: i32,
    pub unknown_dependency_package_count: i32,
    pub reason: Option<String>,
    pub cyclonedx_signature: Option<String>,
    pub spdx_signature: Option<String>,
    pub public_key: Option<String>,
}

pub async fn list_visible_latest_release_sboms<C: ConnectionTrait>(
    db: &C,
    product: ProductId,
    before: Option<ProductReleaseId>,
    limit: u32,
) -> Result<Vec<CustomerReleaseSbomRow>, DbErr> {
    let query = CUSTOMER_PAGE_RELEASES.bind([
        product.into_inner().into(),
        before.map(ProductReleaseId::into_inner).into(),
        i64::from(limit).into(),
    ]);
    CustomerReleaseSbomRow::find_by_statement(query)
        .all(db)
        .await
}

#[derive(Clone, Debug, PartialEq, FromQueryResult)]
pub struct PublishedSbomRow {
    pub id: ReleasedSbomId,
    pub version: String,
    pub document_version: i32,
    pub published_at: chrono::NaiveDateTime,
}

pub async fn load_published_sboms_for_product<C: ConnectionTrait>(
    db: &C,
    product: ProductId,
) -> Result<Vec<PublishedSbomRow>, DbErr> {
    EReleasedSbom::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::released_sbom::Relation::Release.def(),
        )
        .filter(CProductRelease::Product.eq(product))
        .filter(CProductRelease::Version.is_not_null())
        .select_only()
        .column(CReleasedSbom::Id)
        .column(CProductRelease::Version)
        .column(CReleasedSbom::DocumentVersion)
        .column(CReleasedSbom::PublishedAt)
        .order_by_desc(CReleasedSbom::PublishedAt)
        .order_by_desc(CReleasedSbom::Id)
        .into_model()
        .all(db)
        .await
}

pub async fn load_published_sboms_for_release<C: ConnectionTrait>(
    db: &C,
    release: ProductReleaseId,
) -> Result<Vec<ReleasedSbomListRow>, DbErr> {
    EReleasedSbom::find()
        .filter(CReleasedSbom::Release.eq(release))
        .order_by_desc(CReleasedSbom::DocumentVersion)
        .into_partial_model()
        .all(db)
        .await
}

pub async fn find_published_sbom<C: ConnectionTrait>(
    db: &C,
    release: impl Into<Condition>,
    document_version: Option<i32>,
) -> Result<Option<ReleasedSbomListRow>, DbErr> {
    let number = document_version.map(|number| CReleasedSbom::DocumentVersion.eq(number));
    EReleasedSbom::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::released_sbom::Relation::Release.def(),
        )
        .filter(release)
        .filter(Condition::all().add_option(number))
        .order_by_desc(CReleasedSbom::DocumentVersion)
        .into_partial_model()
        .one(db)
        .await
}
