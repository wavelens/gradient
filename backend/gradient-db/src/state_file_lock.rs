/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Multiple server instances start at the same time. They apply the same state file. A missing
//! lock can cause both instances to insert the same users and projects. One can then fail with a
//! duplicate key error.

use crate::advisory_locks::STATE_APPLY_LOCK;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr};

crate::sql! {
    STATE_APPLY_LOCK_WAIT = "SELECT pg_advisory_xact_lock($1)",
        params = [Int(STATE_APPLY_LOCK)],
        tier = Hot;
}

pub async fn acquire_apply_lock(transaction: &DatabaseTransaction) -> Result<(), DbErr> {
    transaction
        .execute_raw(STATE_APPLY_LOCK_WAIT.bind([STATE_APPLY_LOCK.into()]))
        .await?;
    Ok(())
}
