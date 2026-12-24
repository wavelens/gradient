/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::session::Session;
use gradient_core::build_logs::{BuildLog, find_build_log};
use gradient_db::cache_paths::served_path;
use gradient_types::OriginalStorePath;

pub async fn read_log(
    session: &Session,
    path: OriginalStorePath,
) -> anyhow::Result<Option<String>> {
    let Some(drv) = derivation_of(session, path).await? else {
        return Ok(None);
    };

    let db = &session.handles.db;
    let caches =
        gradient_db::caches::by_ids(&db.web_db, session.readable_cache_ids_or_closed_error()?)
            .await?;
    let found = find_build_log(
        &db.web_db,
        &db.user_supplied_url_http_client,
        &db.config.secrets.crypt_file,
        db.storage.log_storage.as_ref(),
        &caches,
        &session.mapper,
        &drv,
    )
    .await?;

    Ok(match found {
        Some(BuildLog::Stored(attempt)) => Some(db.storage.log_storage.read(attempt).await?),
        Some(BuildLog::Upstream(text)) => Some(text),
        None => None,
    })
}

async fn derivation_of(
    session: &Session,
    path: OriginalStorePath,
) -> anyhow::Result<Option<OriginalStorePath>> {
    if path.name().ends_with(".drv") {
        return Ok(Some(path));
    }

    let stored = session.mapper.inbound(&path);
    let served = served_path(
        &session.handles.db.web_db,
        session.readable_cache_ids_or_closed_error()?,
        stored.hash(),
    )
    .await?;
    let Some(deriver) = served.and_then(|served| served.deriver) else {
        return Ok(None);
    };

    Ok(Some(OriginalStorePath::parse(
        &session.mapper.outbound_text(&deriver)?,
    )?))
}
