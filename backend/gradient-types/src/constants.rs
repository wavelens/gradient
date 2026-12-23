/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

pub const MAX_BUILD_REQUEST_SIZE: usize = 20 * 1024 * 1024;
pub const UPLOAD_SESSION_TTL: Duration = Duration::from_secs(3600);
pub const OPEN_CONNECTION_ACCESS_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
pub const OPEN_CONNECTION_ACCESS_RECHECK_MAX_DELAY: Duration = Duration::from_secs(2);
pub const OPEN_CONNECTION_FAILED_ACCESS_CHECK_RETRY_DURATION: Duration = Duration::from_secs(120);

pub const TAR_ZSTD_LEVEL: i32 = 1;
/// Level 0 is selecting the zstd default.
pub const LOG_CHUNK_ZSTD_LEVEL: i32 = 0;
