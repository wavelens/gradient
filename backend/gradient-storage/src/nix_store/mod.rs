/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod daemon;
mod gc_roots;

pub use self::daemon::{DaemonConnection, NarPathMetadata, NixDaemonStore};
pub use self::gc_roots::GcRootSymlinkDirectory;
