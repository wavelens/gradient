/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use async_trait::async_trait;
use gradient_secret::SecretString;

use crate::messages::{
    BuildMetrics, BuildOutput, CachedPath, DiscoveredDerivation, FailedPeer, GradientCapabilities,
    QueryMode,
};
use crate::rejection::Rejection;

pub type NarStream = Box<dyn tokio::io::AsyncRead + Send + Unpin>;

#[async_trait]
pub trait WorkerStore: Send + Sync {
    async fn has_path(&self, store_path: &str) -> Result<bool>;

    async fn add_nar(&self, name: &str, nar: NarStream) -> Result<String>;

    async fn local_store_valid_path_hashes(&self) -> Result<Vec<String>>;
}

#[async_trait]
pub trait DrvReader: Send + Sync {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>>;

    async fn keep_derivation_file(&self, _store_path: &str) {}

    async fn store_drv_and_deps(&self, _store_path: &str) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
pub trait JobReporter: Send + Sync {
    fn start_phase(&self, phase: crate::types::JobPhase) -> Box<dyn Send> {
        let _ = phase;
        Box::new(())
    }

    async fn query_cache(&self, paths: Vec<String>, mode: QueryMode) -> Result<Vec<CachedPath>>;

    async fn query_upstream(&self, path: String) -> Result<Option<CachedPath>>;

    async fn query_known_derivations(&self, drv_paths: Vec<String>) -> Result<Vec<String>>;

    fn server_supports_short_entry_points(&self) -> bool;

    async fn wait_and_query_known_derivations(
        &self,
        entry_points: Vec<(String, String)>,
    ) -> Result<Vec<String>>;

    async fn report_fetching(&mut self) -> Result<()>;
    async fn report_fetch_result(
        &mut self,
        flake_source: Option<String>,
        flake_generated: bool,
        nix_channel_pins: Vec<crate::types::NixChannelInputPinned>,
    ) -> Result<()>;

    async fn report_input_update(
        &mut self,
        candidate_lock: String,
        bumped: Vec<crate::messages::BumpedInputWire>,
    ) -> Result<()> {
        let _ = (candidate_lock, bumped);
        Ok(())
    }

    async fn report_input_expansion(&mut self, matched: Vec<String>) -> Result<()> {
        let _ = matched;
        Ok(())
    }

    async fn report_input_sources(
        &mut self,
        sources: Vec<crate::messages::FlakeInputSourceWire>,
    ) -> Result<()> {
        let _ = sources;
        Ok(())
    }

    async fn report_git_ssh_host_key_observations(
        &mut self,
        observations: Vec<crate::types::GitSshHostKeyObservation>,
    ) -> Result<()> {
        let _ = observations;
        Ok(())
    }
    async fn report_evaluating_flake(&mut self) -> Result<()>;
    async fn report_evaluating_derivations(&mut self) -> Result<()>;
    async fn report_eval_result(
        &self,
        derivations: Vec<DiscoveredDerivation>,
        warnings: Vec<String>,
        errors: Vec<String>,
    ) -> Result<()>;

    async fn report_package_descriptions(
        &self,
        descriptions: Vec<crate::types::DerivationMetaReport>,
    ) -> Result<()>;

    fn should_push_drv_files(&self) -> bool;

    fn eval_result_batch_byte_limit(&self) -> usize {
        crate::constants::BULK_CHUNK_SIZE
    }

    async fn push_paths(&self, paths: &[(String, Option<u64>)]) -> Result<()>;

    async fn pull_paths(
        &self,
        paths: Vec<String>,
        progress: std::sync::Arc<dyn InputProgressSink>,
    ) -> Result<()>;

    async fn register_realisations(
        &self,
        realisations: Vec<crate::types::Realisation>,
    ) -> Result<()>;

    async fn request_import(&self, drv_paths: Vec<String>) -> Result<crate::types::ImportOutcome>;

    async fn request_input(
        &self,
        request: String,
        progress: std::sync::Arc<dyn InputProgressSink>,
    ) -> Result<crate::types::InputOutcome>;

    async fn report_building(&mut self, build_id: String) -> Result<()>;
    async fn report_build_output(
        &mut self,
        build_id: String,
        outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        substituted: bool,
    ) -> Result<()>;
    async fn send_log_chunk(&mut self, data: Vec<u8>) -> Result<()>;
    async fn send_eval_message(
        &mut self,
        level: crate::messages::EvalMessageLevel,
        source: &str,
        message: &str,
    ) -> Result<()>;

    fn eval_progress_sink(&self) -> std::sync::Arc<dyn EvalProgressSink>;
}

#[async_trait]
pub trait EvalProgressSink: Send + Sync {
    async fn report(&self, progress: crate::types::EvalProgress);
}

pub trait InputProgressSink: Send + Sync {
    fn transfer(&self, bytes_done: u64, bytes_total: Option<u64>);
}

#[async_trait]
pub trait PeerIdentity: Send + Sync {
    fn peer_id(&self) -> String;

    async fn tokens_for(&self, peers: &[String]) -> Result<Vec<(String, SecretString)>>;
}

#[async_trait]
pub trait CapabilitiesProvider: Send + Sync {
    async fn capabilities(&self) -> GradientCapabilities;
}

#[derive(Debug, Clone, PartialEq)]
pub enum AuthOutcome {
    Accept {
        authorized_peers: Vec<String>,
        failed_peers: Vec<FailedPeer>,
        granted_capabilities: GradientCapabilities,
        user_url_destination_allowlist: Vec<String>,
    },
    Reject(Rejection),
}

#[async_trait]
pub trait PeerAuthority: Send + Sync {
    type Challenge: Send;

    fn hide_registered_projects(&self) -> bool {
        false
    }

    async fn challenge(&self, claimed: &str) -> Result<(Self::Challenge, Vec<String>)>;

    async fn authorize(
        &self,
        claimed: &str,
        challenge: Self::Challenge,
        tokens: &[(String, SecretString)],
        advertised: GradientCapabilities,
    ) -> Result<AuthOutcome>;
}

#[async_trait]
pub trait DialerAuthority: Send + Sync {
    async fn admit(&self, worker_id: &str, advertised: GradientCapabilities)
    -> Result<AuthOutcome>;
}

#[async_trait]
pub trait DialerVerifier: Send + Sync {
    async fn verify(&self, worker_id: &str, tokens: &[(String, SecretString)]) -> bool;
}
