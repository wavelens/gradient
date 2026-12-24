/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
pub use gradient_api_types::NarStoreKind;
use gradient_derive::config_group;

#[config_group("storage")]
#[derive(Args, Debug, Clone)]
pub struct StorageKindArgs {
    /// Backends for NAR files. `file` can store NAR files under
    /// {option}`services.gradient.baseDir`. `s3` can store NAR files in buckets of
    /// {option}`services.gradient.s3.bucket`. `nix-store` can save store paths on the host's
    /// `/nix/store`. Garbage collector roots in {option}`services.gradient.nixStore.gcrootsDir`
    /// keep those paths on that host.
    #[arg(value_enum, default_value_t = NarStoreKind::File)]
    #[show_in_admin_config_view]
    pub backend: NarStoreKind,
}
