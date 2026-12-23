/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use bytes::Bytes;
use futures::stream::BoxStream;
use harmonia_protocol::daemon::{DaemonResult, DaemonStore};
use harmonia_protocol::valid_path_info::UnkeyedValidPathInfo;
use harmonia_store_path::{StorePath, StorePathHash, StorePathSet};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use tokio::io::AsyncBufRead;

/// Both ssh-ng:// and grpc:// transports provide these store features. The protocol of the Nix daemon cannot offer an operation for them.
pub trait StoreFeaturesBeyondDaemonProtocol: DaemonStore {
    fn read_build_log<'a>(
        &'a mut self,
        drv_path: &'a StorePath,
    ) -> impl Future<Output = DaemonResult<Option<Bytes>>> + Send + 'a;

    fn query_paths_info<'a>(
        &'a mut self,
        paths: &'a StorePathSet,
    ) -> impl Future<Output = DaemonResult<HashMap<StorePath, UnkeyedValidPathInfo>>> + Send + 'a;

    fn query_hash_parts_with_paths<'a>(
        &'a mut self,
        hashes: &'a [StorePathHash],
    ) -> impl Future<Output = DaemonResult<HashSet<StorePathHash>>> + Send + 'a;

    #[expect(
        clippy::type_complexity,
        reason = "An alias would hide the reader type from callers."
    )]
    fn nar_readers_from_paths<'a>(
        &'a mut self,
        paths: &'a [StorePath],
    ) -> impl Future<
        Output = DaemonResult<BoxStream<'static, DaemonResult<Pin<Box<dyn AsyncBufRead + Send>>>>>,
    > + Send
    + 'a;
}
