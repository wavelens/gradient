/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! All Postgres advisory lock numbers for the server. A single list can stop two features from
//! picking the same number by mistake.

pub const FOLD_LOCK: i64 = 640;

pub const SHARED_BUILD_LOCK_NAMESPACE: i32 = 643;

pub const SCHEMA_PREPARATION_LOCK: i64 = 646;

pub const SUBSCRIPTION_SIGNATURE_BACKFILL_ADVISORY_LOCK_CLASS: i32 = 647;

pub const LIVE_SERVER_LOCK_CLASS: i32 = 648;

pub const PERIODIC_MAINTENANCE_LOCK_CLASS: i32 = 649;

pub const SSH_EVALUATION_LOCK_CLASS: i32 = 650;

pub const STATE_APPLY_LOCK: i64 = 651;

pub const PROXY_WORKER_LIST_LOCK_CLASS: i32 = 652;
