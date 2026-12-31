/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU64, NonZeroUsize};

use clap::Args;
use gradient_derive::config_group;

#[config_group("upload")]
#[derive(Args, Debug, Clone)]
pub struct UploadArgs {
    /// The number of uploads over 1 MiB (NAR and eval cache segments) that transfer data at the
    /// same time. All workers, REST clients and SSH `nix copy` clients share this limit. Smaller
    /// uploads have a dedicated pool of 128 slots. Uploads from workers count against this limit
    /// until all bytes arrived. The same number of received worker uploads can then be checked and
    /// stored at the same time. Uploads over SSH count until their objects reach storage. Other
    /// uploads wait for free capacity. A single `nix copy` can take at most half of these slots,
    /// with a minimum of one.
    /// REST uploads count against this limit only during the check and the import. The transfer
    /// from the client has a separate limit of 64 uploads.
    /// This value can also delay builds. A build with a large upload can wait while half this value
    /// of other large uploads are scheduled.
    #[arg(default_value = "8")]
    pub concurrency: NonZeroUsize,

    /// Total size in bytes of admitted uploads. Uploads that exceed the remaining budget wait.
    /// An upload larger than the whole budget can run alone once nothing else is in flight.
    #[arg(default_value = "8589934592")]
    pub bytes_budget: NonZeroU64,

    /// Seconds granted worker uploads can go without data before they lose their permit and
    /// their workers receive a request to retry. Workers can pause an upload for up to 120 seconds
    /// while they wait for an upstream cache. Smaller values can interrupt such uploads.
    #[arg(default_value = "300")]
    pub lease_idle_secs: NonZeroU64,

    /// The number of seconds a NAR upload to the cache upload endpoint waits for a permit. The
    /// upload endpoint can return a 503 response with `Retry-After` if the wait expires. New store
    /// paths sent over SSH with `nix copy` wait up to 10 minutes, since `nix copy` can't retry.
    /// Store paths in the cache don't need a permit.
    #[arg(default_value = "30")]
    pub rest_wait_secs: NonZeroU64,
}
