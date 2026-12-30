/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Keep this row lock order for products, releases, and their SBOM rows. All transactions take row locks in this order. Multiple rows in one table follow the order of their id.
//! 1. `project`
//! 2. `task`
//! 3. `product`
//! 4. `package_field_override`
//! 5. `evaluation`: first all builds, then their SBOM evaluations
//! 6. `product_release`
//! 7. `released_sbom`
//! 8. `pending_delivery`: descending `kind`, then `key`
//!
//! Transactions that need several builds lock all builds at `lock_builds_for_reading` before the first change to a release.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::events::release::StateChanged;
use gradient_types::*;
use gradient_util::sync::Mutex;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, ExprTrait, FromQueryResult,
    Iterable, QueryFilter, QueryOrder, QuerySelect,
};

use crate::evaluations::release_ready;
use crate::lookup::by_id;

/// Stored in `numbers_key` when only the time limit of a lock file reader keeps the numbers from being final.
pub const LOCK_READER_TIMED_OUT: &str = "lock_reader_timed_out";

const NEWEST_RELEASES_PER_PRODUCT: u32 = 10;
const MIN_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);

crate::sql! {
    RELEASES_READ_BY_SBOM_EVALUATION = "SELECT r.id, p.task FROM product_release r JOIN product p ON p.id = r.product \
         WHERE r.sbom_evaluation = $1 OR r.next_release_build = $2",
        params = [EvaluationId, EvaluationId];

    RELEASES_OF_BUILT_DERIVATION = "SELECT r.id FROM product_release r \
         WHERE (r.evaluation = $1 OR r.next_release_build = $1) \
           AND EXISTS (SELECT 1 FROM entry_point ep \
                       WHERE ep.evaluation = $1 AND ep.derivation = $2 AND ep.eval = ANY(r.packages)) \
         ORDER BY r.version IS NOT NULL, r.created_at DESC, r.id DESC",
        params = [EvaluationId, DerivationId];

    NEWEST_RELEASES_BY_PRODUCT = "SELECT product, \
             (array_agg(id) FILTER (WHERE position = 1 AND version IS NOT NULL))[1] AS newest_release, \
             (array_agg(id) FILTER (WHERE position = 1 AND version IS NULL))[1] AS next_release, \
             count(*) FILTER (WHERE position > 1 AND version IS NOT NULL AND to_fix) AS older_releases_to_fix \
         FROM ( \
             SELECT r.product, r.id, r.version, \
                row_number() OVER (PARTITION BY r.product, r.version IS NULL ORDER BY r.created_at DESC, r.id DESC) AS position, \
                NOT EXISTS (SELECT 1 FROM released_sbom s WHERE s.release = r.id) \
                    AND (r.failure IS NOT NULL OR coalesce(r.evaluation, r.next_release_build) IS NULL OR cardinality(r.open_question_keys) > 0 \
                         OR r.all_packages_known IS FALSE AND r.numbers_key IS NOT NULL) AS to_fix \
             FROM product_release r WHERE r.product = ANY($1::uuid[])) numbered \
         GROUP BY product",
        params = [NewUuids(64)];

    NEWEST_PUBLISHED_SBOMS = "SELECT DISTINCT ON (release) release, document_version, published_at, open_questions \
         FROM released_sbom WHERE release = ANY($1::uuid[]) ORDER BY release, document_version DESC",
        params = [NewUuids(64)];
}

crate::sql_fn! {
    RELEASES_BY_PRODUCT = || format!(
        "SELECT product, id, has_more FROM ( \
             SELECT product, id, version, created_at, shown, \
                bool_or(NOT shown) OVER (PARTITION BY product) AS has_more \
             FROM ( \
                 SELECT r.product, r.id, r.version, r.created_at, \
                    row_number() OVER (PARTITION BY r.product, r.version IS NULL ORDER BY r.created_at DESC, r.id DESC) <= {NEWEST_RELEASES_PER_PRODUCT} \
                    OR NOT EXISTS (SELECT 1 FROM released_sbom s WHERE s.release = r.id) \
                       AND (r.failure IS NOT NULL OR coalesce(r.evaluation, r.next_release_build) IS NULL OR coalesce(cardinality(r.open_question_keys), 0) > 0 OR r.all_packages_known IS FALSE \
                            OR r.open_question_keys IS NOT NULL AND (r.numbers_key IS NULL OR r.numbers_key = '{LOCK_READER_TIMED_OUT}')) AS shown \
                 FROM product_release r WHERE r.product = ANY($1::uuid[])) numbered) marked \
         WHERE shown ORDER BY version IS NOT NULL, created_at DESC, id DESC"
    ),
        params = [NewUuids(64)];

    RELEASES_WITH_REBUILT_TAG = || format!(
        "SELECT r.id FROM product_release r \
         JOIN product p ON p.id = r.product \
         JOIN evaluation own ON own.id = r.evaluation \
         JOIN \"commit\" own_commit ON own_commit.id = own.commit \
         CROSS JOIN LATERAL ( \
             SELECT c.hash FROM evaluation run JOIN \"commit\" c ON c.id = run.commit \
             WHERE run.task = p.task AND run.branch = '{tag}' || r.git_tag_name \
               AND run.kind = {normal} AND NOT run.only_evaluate AND c.hash <> '' \
               AND EXISTS (SELECT 1 FROM evaluation finished \
                           WHERE finished.task = run.task AND finished.branch = run.branch \
                             AND finished.commit = run.commit AND finished.kind IN ({normal}, {retry}, {recovery}) \
                             AND finished.status IN ({terminal})) \
             ORDER BY run.created_at DESC, run.id DESC LIMIT 1) newest \
         WHERE r.id = ANY($1::uuid[]) AND r.git_tag_name IS NOT NULL AND newest.hash <> own_commit.hash",
        tag = branch_key::TAG_REFS,
        normal = i32::from(EvaluationKind::Normal),
        retry = i32::from(EvaluationKind::Retry),
        recovery = i32::from(EvaluationKind::DrvRecovery),
        terminal = crate::sql::status::eval_in(&[EvaluationStatus::Completed, EvaluationStatus::Failed]),
    ),
        params = [NewUuids(64)];
}

#[derive(FromQueryResult)]
struct ReleaseWithTask {
    id: ProductReleaseId,
    task: TaskId,
}

pub async fn publish_release_state_changed<C: ConnectionTrait>(
    db: &C,
    bus: &EventBus,
    evaluation: &MEvaluation,
) -> Result<(), DbErr> {
    let releases = ReleaseWithTask::find_by_statement(RELEASES_READ_BY_SBOM_EVALUATION.bind([
        evaluation.id.into_inner().into(),
        evaluation.previous.map(EvaluationId::into_inner).into(),
    ]))
    .all(db)
    .await?;
    for release in releases {
        bus.publish(StateChanged {
            release: release.id,
            task: release.task,
        });
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct ReleaseStateRateLimitedPublisher {
    published_at: Arc<Mutex<HashMap<EvaluationId, Instant>>>,
}

impl ReleaseStateRateLimitedPublisher {
    pub async fn publish_if_due<C: ConnectionTrait>(
        &self,
        db: &C,
        bus: &EventBus,
        sbom_evaluation: EvaluationId,
    ) -> Result<(), DbErr> {
        if !self.is_due(sbom_evaluation, Instant::now()) {
            return Ok(());
        }
        match by_id::<EEvaluation, _>(db, sbom_evaluation).await? {
            Some(evaluation) => publish_release_state_changed(db, bus, &evaluation).await,
            None => Ok(()),
        }
    }

    fn is_due(&self, sbom_evaluation: EvaluationId, now: Instant) -> bool {
        let mut published_at = self.published_at.lock();
        published_at.retain(|_, at| now.duration_since(*at) < MIN_PUBLISH_INTERVAL);
        if published_at.contains_key(&sbom_evaluation) {
            return false;
        }
        published_at.insert(sbom_evaluation, now);
        true
    }
}

pub async fn of_products<C: ConnectionTrait>(
    db: &C,
    products: &[ProductId],
) -> Result<Vec<MProductRelease>, DbErr> {
    crate::fetch_in_chunks(products, |chunk| async move {
        EProductRelease::find()
            .filter(CProductRelease::Product.is_in(chunk))
            .order_by_desc(CProductRelease::CreatedAt)
            .order_by_desc(CProductRelease::Id)
            .all(db)
            .await
    })
    .await
}

pub async fn products_with_published_sbom<C: ConnectionTrait>(
    db: &C,
    products: &[ProductId],
) -> Result<HashSet<ProductId>, DbErr> {
    let published: Vec<ProductId> = crate::fetch_in_chunks(products, |chunk| async move {
        EProductRelease::find()
            .select_only()
            .column(CProductRelease::Product)
            .distinct()
            .inner_join(gradient_entity::released_sbom::Entity)
            .filter(CProductRelease::Product.is_in(chunk))
            .into_tuple()
            .all(db)
            .await
    })
    .await?;
    Ok(published.into_iter().collect())
}

#[derive(Clone, Debug, PartialEq, FromQueryResult)]
pub struct ProductReleaseWithQuestionCount {
    #[sea_orm(nested)]
    pub release: MProductRelease,
    pub open_questions: Option<i32>,
}

pub async fn load_releases_for_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[ProductReleaseId],
) -> Result<Vec<ProductReleaseWithQuestionCount>, DbErr> {
    let rows = crate::fetch_in_chunks(ids, |chunk| async move {
        EProductRelease::find()
            .select_only()
            .columns(
                CProductRelease::iter().filter(|c| !matches!(c, CProductRelease::OpenQuestionKeys)),
            )
            .column_as(
                Expr::cust("NULL::text[]"),
                CProductRelease::OpenQuestionKeys,
            )
            .column_as(
                Expr::cust("cardinality(open_question_keys)"),
                "open_questions",
            )
            .filter(CProductRelease::Id.is_in(chunk))
            .into_model::<ProductReleaseWithQuestionCount>()
            .all(db)
            .await
    })
    .await?;
    let mut by_id: HashMap<_, _> = rows.into_iter().map(|row| (row.release.id, row)).collect();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct ProductReleaseRow {
    pub product: ProductId,
    pub id: ProductReleaseId,
    pub has_more: bool,
}

pub async fn release_groups_by_product<C: ConnectionTrait>(
    db: &C,
    products: &[ProductId],
) -> Result<HashMap<ProductId, Vec<ProductReleaseRow>>, DbErr> {
    let ids = as_uuids(products.iter().copied());
    let rows = ProductReleaseRow::find_by_statement(RELEASES_BY_PRODUCT.bind([ids.into()]))
        .all(db)
        .await?;
    let mut groups: HashMap<_, Vec<_>> = HashMap::new();
    for row in rows {
        groups.entry(row.product).or_default().push(row);
    }
    Ok(groups)
}

#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct NewestReleasesOfProduct {
    pub product: ProductId,
    pub newest_release: Option<ProductReleaseId>,
    pub next_release: Option<ProductReleaseId>,
    pub older_releases_to_fix: i64,
}

pub async fn newest_releases_by_product<C: ConnectionTrait>(
    db: &C,
    products: &[ProductId],
) -> Result<HashMap<ProductId, NewestReleasesOfProduct>, DbErr> {
    let ids = as_uuids(products.iter().copied());
    let statement = NEWEST_RELEASES_BY_PRODUCT.bind([ids.into()]);
    let rows = NewestReleasesOfProduct::find_by_statement(statement)
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|row| (row.product, row)).collect())
}

fn as_uuids<I: Into<uuid::Uuid>>(ids: impl IntoIterator<Item = I>) -> Vec<uuid::Uuid> {
    ids.into_iter().map(Into::into).collect()
}

pub async fn older_release_ids<C: ConnectionTrait>(
    db: &C,
    product: ProductId,
    before: Option<&MProductRelease>,
    limit: u64,
) -> Result<Vec<ProductReleaseId>, DbErr> {
    let older = before.map(|before| {
        CProductRelease::CreatedAt
            .lt(before.created_at)
            .or(CProductRelease::CreatedAt
                .eq(before.created_at)
                .and(CProductRelease::Id.lt(before.id)))
    });
    EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(CProductRelease::Product.eq(product))
        .filter(CProductRelease::Version.is_not_null())
        .filter(Condition::all().add_option(older))
        .order_by_desc(CProductRelease::CreatedAt)
        .order_by_desc(CProductRelease::Id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
}

pub async fn changed_sbom_release_ids<C: ConnectionTrait>(
    db: &C,
    product: ProductId,
) -> Result<Vec<ProductReleaseId>, DbErr> {
    EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(CProductRelease::Product.eq(product))
        .filter(CProductRelease::ChangedSincePublished.eq(true))
        .order_by_desc(CProductRelease::CreatedAt)
        .order_by_desc(CProductRelease::Id)
        .into_tuple()
        .all(db)
        .await
}

pub async fn created_release_ids<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<ProductReleaseId>, DbErr> {
    let uses_evaluation = CProductRelease::Evaluation
        .eq(evaluation)
        .or(CProductRelease::NextReleaseBuild.eq(evaluation));
    EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(uses_evaluation)
        .order_by_asc(CProductRelease::Version.is_not_null())
        .order_by_desc(CProductRelease::CreatedAt)
        .order_by_desc(CProductRelease::Id)
        .into_tuple()
        .all(db)
        .await
}

pub async fn release_ids_for_build_job_package<C: ConnectionTrait>(
    db: &C,
    job: &MBuildJob,
) -> Result<Vec<ProductReleaseId>, DbErr> {
    let ids = [
        job.evaluation.into_inner().into(),
        job.derivation.into_inner().into(),
    ];
    release_ids(
        db.query_all_raw(RELEASES_OF_BUILT_DERIVATION.bind(ids))
            .await?,
    )
}

fn release_ids(rows: Vec<sea_orm::QueryResult>) -> Result<Vec<ProductReleaseId>, DbErr> {
    rows.iter()
        .map(|row| row.try_get("", "id").map(ProductReleaseId::new))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, FromQueryResult)]
pub struct PublishedSbomVersion {
    pub release: ProductReleaseId,
    pub document_version: i32,
    pub published_at: chrono::NaiveDateTime,
    pub open_questions: i32,
}

pub async fn latest_released_sbom_number_and_date<C: ConnectionTrait>(
    db: &C,
    releases: &[ProductReleaseId],
) -> Result<HashMap<ProductReleaseId, PublishedSbomVersion>, DbErr> {
    let ids = as_uuids(releases.iter().copied());
    let rows = PublishedSbomVersion::find_by_statement(NEWEST_PUBLISHED_SBOMS.bind([ids.into()]))
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|row| (row.release, row)).collect())
}

pub async fn rebuilt_tag_release_ids<C: ConnectionTrait>(
    db: &C,
    releases: &[ProductReleaseId],
) -> Result<HashSet<ProductReleaseId>, DbErr> {
    let ids = as_uuids(releases.iter().copied());
    let rows = db
        .query_all_raw(RELEASES_WITH_REBUILT_TAG.bind([ids.into()]))
        .await?;
    Ok(release_ids(rows)?.into_iter().collect())
}

pub async fn running_tag_evaluations<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Vec<(String, EvaluationId)>, DbErr> {
    let running = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .filter(CEvaluation::Branch.starts_with(branch_key::TAG_REFS))
        .filter(release_ready::list_filter())
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .all(db)
        .await?;
    let mut seen = HashSet::new();
    Ok(running
        .into_iter()
        .filter_map(|run| Some((branch_key::tag_name(&run.branch)?.to_owned(), run.id)))
        .filter(|(tag, _)| seen.insert(tag.clone()))
        .collect())
}
