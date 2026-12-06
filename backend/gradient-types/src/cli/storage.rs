/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::{Args, ValueEnum};
use gradient_derive::config_group;
use serde::{Deserialize, Serialize};

#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NarStoreKind {
    File,
    S3,
    NixStore,
}

impl std::fmt::Display for NarStoreKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::File => "file",
            Self::S3 => "s3",
            Self::NixStore => "nix-store",
        })
    }
}

#[config_group("storage")]
#[derive(Args, Debug, Clone)]
pub struct StorageKindArgs {
    /// Backends for NAR files. `file` can store NAR files under
    /// {option}`services.gradient.baseDir`. `s3` can store NAR files in buckets of
    /// {option}`services.gradient.s3.bucket`. `nix-store` can save store paths on the host's
    /// `/nix/store`. Garbage collector roots in {option}`services.gradient.nixStore.gcrootsDir`
    /// keep those paths on that host.
    #[arg(value_enum, default_value_t = NarStoreKind::File)]
    pub backend: NarStoreKind,
}
