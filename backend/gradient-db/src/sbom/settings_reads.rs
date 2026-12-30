/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_types::*;
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, Iterable, QueryFilter, QueryOrder,
    QuerySelect, Select,
};

pub const MAX_SBOM_ENTRIES_PER_KIND: usize = 200;

pub async fn load_project_custom_licenses<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MCustomLicense>, DbErr> {
    ECustomLicense::find()
        .filter(CCustomLicense::Project.eq(project))
        .order_by_asc(CCustomLicense::LicenseRef)
        .all(db)
        .await
}

fn all_projects_lock_reader_query_without_wasm() -> Select<ELockFileParser> {
    let others = CLockFileParser::iter().filter(|column| !matches!(column, CLockFileParser::Wasm));
    ELockFileParser::find()
        .select_only()
        .columns(others)
        .column_as(
            Expr::cust("CASE WHEN wasm IS NOT NULL THEN ''::bytea END"),
            "wasm",
        )
}

pub(super) fn project_lock_reader_query_without_wasm(
    project: ProjectId,
) -> Select<ELockFileParser> {
    all_projects_lock_reader_query_without_wasm().filter(CLockFileParser::Project.eq(project))
}

pub async fn load_all_project_lock_file_readers_by_name<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<MLockFileParser>, DbErr> {
    all_projects_lock_reader_query_without_wasm()
        .order_by_asc(CLockFileParser::Name)
        .order_by_asc(CLockFileParser::Id)
        .all(db)
        .await
}

pub async fn load_project_lock_file_parsers_by_name<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MLockFileParser>, DbErr> {
    project_lock_reader_query_without_wasm(project)
        .order_by_asc(CLockFileParser::Name)
        .order_by_asc(CLockFileParser::Id)
        .all(db)
        .await
}

pub async fn load_lock_reader_wasm_checksums_by_id<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<HashMap<LockFileParserId, String>, DbErr> {
    let checksums: Vec<(LockFileParserId, String)> = ELockFileParser::find()
        .filter(CLockFileParser::Project.eq(project))
        .filter(CLockFileParser::Wasm.is_not_null())
        .select_only()
        .column(CLockFileParser::Id)
        .column_as(Expr::cust("encode(sha256(wasm), 'hex')"), "wasm_sha256")
        .into_tuple()
        .all(db)
        .await?;
    Ok(checksums.into_iter().collect())
}

pub async fn load_project_file_patterns<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MProjectFilePattern>, DbErr> {
    EProjectFilePattern::find()
        .filter(CProjectFilePattern::Project.eq(project))
        .order_by_asc(CProjectFilePattern::FilePattern)
        .all(db)
        .await
}

pub async fn find_writable_cache<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<Option<MCache>, DbErr> {
    find_writable_cache_matching_condition(db, project, CCache::Name.eq(name)).await
}

pub async fn find_writable_signing_cache<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Option<MCache>, DbErr> {
    let manufacturer = EManufacturer::find_by_id(project).one(db).await?;
    match manufacturer.and_then(|manufacturer| manufacturer.signing_cache) {
        Some(cache) => {
            find_writable_cache_matching_condition(db, project, CCache::Id.eq(cache)).await
        }
        None => Ok(None),
    }
}

async fn find_writable_cache_matching_condition<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    condition: SimpleExpr,
) -> Result<Option<MCache>, DbErr> {
    let Some(cache) = ECache::find().filter(condition).one(db).await? else {
        return Ok(None);
    };
    let writable = [
        CacheSubscriptionMode::ReadWrite,
        CacheSubscriptionMode::WriteOnly,
    ];
    let subscription = EProjectCache::find()
        .filter(CProjectCache::Project.eq(project))
        .filter(CProjectCache::Cache.eq(cache.id))
        .filter(CProjectCache::Mode.is_in(writable))
        .one(db)
        .await?;
    Ok(subscription.map(|_| cache))
}
