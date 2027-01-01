/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::panic::AssertUnwindSafe;

use anyhow::anyhow;
use futures::FutureExt;
use gradient_derivation::FileToAddByHand;
use gradient_eval::pool::EvalWorkerCrash;
use gradient_wire::messages::{BuildFailureKind, BuildMetrics};
use gradient_worker_client::connection::{Unresponsive, WriterUnavailable};
use gradient_worker_client::download_reader::SharedDownloadError;
use gradient_worker_client::nar_send_compressed::NarSizeOrHashMismatch;
use gradient_worker_client::upload::CacheFullRefusal;
use harmonia_store_content_address::ContentAddressMethod;

use gradient_util::http_validation::DestinationUrlRejectedError;

use crate::executor::eval::CorruptEvalCache;
use crate::proto::prefetch::{
    CorruptCachedNar, MissingInputs, SubstituteNotOnUpstream, UpstreamNarInfoMissingNarHash,
};

#[derive(Debug)]
pub struct BuildError {
    pub kind: BuildFailureKind,
    pub source: anyhow::Error,
    pub missing_paths: Vec<String>,
    pub metrics: Option<Box<BuildMetrics>>,
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.source)
    }
}
impl std::error::Error for BuildError {}

impl BuildError {
    pub(super) fn new(kind: BuildFailureKind, source: anyhow::Error) -> Self {
        Self {
            kind,
            source,
            missing_paths: Vec::new(),
            metrics: None,
        }
    }
    pub(super) fn with_metrics(self, metrics: BuildMetrics) -> Self {
        Self {
            metrics: Some(Box::new(metrics)),
            ..self
        }
    }
    pub(crate) fn transient(e: impl Into<anyhow::Error>) -> Self {
        Self::new(BuildFailureKind::Transient, e.into())
    }
    pub(crate) fn permanent(e: impl Into<anyhow::Error>) -> Self {
        Self::new(BuildFailureKind::Permanent, e.into())
    }
    pub(crate) fn timeout(e: impl Into<anyhow::Error>) -> Self {
        Self::new(BuildFailureKind::Timeout, e.into())
    }
    #[cfg(feature = "exec")]
    pub(crate) fn guest_boot(e: impl Into<anyhow::Error>) -> Self {
        Self::new(BuildFailureKind::GuestBoot, e.into())
    }
    pub(crate) fn substitute_unavailable(e: impl Into<anyhow::Error>) -> Self {
        Self::new(BuildFailureKind::SubstituteUnavailable, e.into())
    }
    pub(crate) fn inputs_unavailable(
        missing_paths: Vec<String>,
        e: impl Into<anyhow::Error>,
    ) -> Self {
        Self {
            kind: BuildFailureKind::InputsUnavailable,
            source: e.into(),
            missing_paths,
            metrics: None,
        }
    }
    /// An abort must never be reported as `Permanent`.
    /// The server is recording a `Permanent` failure as `BuilderNonzero`.
    /// That status is excluding the shared build from every requeue (#572).
    pub(crate) fn aborted(drv_path: &str) -> Self {
        Self::new(
            BuildFailureKind::Aborted,
            JobAborted(format!("build aborted by server: {drv_path}")).into(),
        )
    }
}

pub(crate) async fn run_job_catching_panic<T>(
    job: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    AssertUnwindSafe(job)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("panic without a message");
            Err(
                BuildError::permanent(anyhow!("the worker hit an internal error: {message}"))
                    .into(),
            )
        })
}

#[derive(Debug)]
pub struct JobAborted(pub String);

impl std::fmt::Display for JobAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for JobAborted {}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReturnJobError {
    #[error(
        "The server committed the build input {0} with other content than the copy that this worker used for the build. The worker returned the build to the server."
    )]
    InputContentMismatch(String),
    #[error(
        "The worker cannot delete old outputs of a build whose inputs were never committed. The worker returned the build to the server. {0:#}"
    )]
    EarlyOutputDeleteFailed(anyhow::Error),
    #[error(
        "The store path {0} is still in use by another build on this worker. That build started before the server committed its inputs. The worker returned the job to the server."
    )]
    StorePathStillHeld(String),
}

impl ReturnJobError {
    pub(crate) fn find_error_in_chain(error: &anyhow::Error) -> Option<&Self> {
        let error = match error.downcast_ref::<BuildError>() {
            Some(classified) => &classified.source,
            None => error,
        };
        error.chain().find_map(|cause| cause.downcast_ref())
    }
}

/// The Nix log tail: 25 lines, so the last 40 lines hold any diagnosis.
const TAIL_LINES: usize = 40;
/// `Cannot build '<drv>'.` and `Reason: ...` sit above the log tail.
const HEAD_LINES: usize = 8;

fn tail_of(msg: &str) -> &str {
    match msg.rmatch_indices('\n').nth(TAIL_LINES - 1) {
        Some((at, _)) => &msg[at + 1..],
        None => msg,
    }
}

/// A 60k line log scans only its header and its tail.
fn diagnosis_lines(msg: &str) -> impl Iterator<Item = &str> {
    msg.lines().take(HEAD_LINES).chain(tail_of(msg).lines())
}

pub(super) fn looks_like_oom(msg: &str) -> bool {
    diagnosis_lines(msg).any(|line| {
        let l = line.to_ascii_lowercase();
        l.contains("out of memory")
            || l.contains("cannot allocate memory")
            || l.contains("oom-killer")
            || l.contains("killed")
    })
}

/// These signatures mark a failure outside the derivation, namely a broken store, a lost nix-daemon, or a builder killed by a stopped nix-daemon.
/// A `Permanent` failure can never re-thaw, so that class can strand the build.
/// Everything wanting that build can then cascade to `DependencyFailed`.
const INFRA_FAILURE_SIGNATURES: &[&str] = &[
    "is not valid",
    "does not exist in the store",
    "no space left on device",
    "cannot connect to daemon",
    "unexpected end-of-file",
    "input/output error",
    "connection reset by peer",
    "broken pipe",
    "failed due to signal 1 (",
    "failed due to signal 2 (",
    "failed due to signal 9 (",
    "failed due to signal 15 (",
];

pub(super) fn looks_like_infra_failure(msg: &str) -> bool {
    diagnosis_lines(msg).any(|line| {
        let l = line.to_ascii_lowercase();
        INFRA_FAILURE_SIGNATURES.iter().any(|s| l.contains(s))
    })
}

const DISK_FAILURE_SIGNATURES: &[&str] = &[
    "no space left on device",
    "disk quota exceeded",
    "read-only file system",
    "input/output error",
    "too many open files",
    "database or disk is full",
];

fn is_worker_disk_error(e: &anyhow::Error) -> bool {
    diagnosis_lines(&format!("{e:#}")).any(|line| {
        let line = line.to_ascii_lowercase();
        DISK_FAILURE_SIGNATURES.iter().any(|s| line.contains(s))
    })
}

/// Only a daemon without resource accounting leaves the message to guess an OOM kill from.
pub(super) fn classify_build_error(msg: &str, oom_kills: Option<u64>) -> BuildFailureKind {
    let out_of_memory = match oom_kills {
        Some(kills) => kills > 0,
        None => looks_like_oom(msg),
    };
    if out_of_memory || looks_like_infra_failure(msg) {
        BuildFailureKind::Transient
    } else {
        BuildFailureKind::Permanent
    }
}

pub(super) fn upload_to_cache_hint(file: &FileToAddByHand) -> String {
    let FileToAddByHand {
        store_path,
        file_name,
        hash_method,
    } = file;
    let algorithm = hash_method.algorithm();
    let add_command = match hash_method.method() {
        ContentAddressMethod::Git => format!(
            "nix --extra-experimental-features 'nix-command git-hashing' store add --mode git \
             --hash-algo {algorithm}"
        ),
        ContentAddressMethod::NixArchive => {
            format!("nix-store --add-fixed --recursive {algorithm}")
        }
        ContentAddressMethod::Flat | ContentAddressMethod::Text => {
            format!("nix-store --add-fixed {algorithm}")
        }
    };
    format!(
        "This build can't download one file automatically. Download that file by hand, add it to \
         the local Nix store and upload it to the Gradient cache for this project. Then start \
         a new evaluation, or run `gradient evaluation retry` once this evaluation is \
         complete.\n\n  \
         {add_command} {file_name}\n  \
         gradient cache upload <CACHE> {store_path}\n\n\
         `gradient project cache list` shows the caches of this project."
    )
}

pub(super) fn classify_prefetch_error(build_id: &str, e: anyhow::Error) -> BuildError {
    tracing::error!(%build_id, error = %e, "input prefetch failed; aborting build");
    if let Some(mi) = e.downcast_ref::<MissingInputs>() {
        BuildError::inputs_unavailable(mi.0.clone(), e)
    } else if let Some(corrupt) = e.chain().find_map(|s| s.downcast_ref::<CorruptCachedNar>()) {
        BuildError::inputs_unavailable(vec![corrupt.0.clone()], e)
    } else {
        BuildError::transient(e)
    }
}

pub(super) fn classify_substitute_failure(build_id: &str, e: anyhow::Error) -> BuildError {
    if e.chain()
        .any(|c| c.is::<SubstituteNotOnUpstream>() || c.is::<DestinationUrlRejectedError>())
    {
        tracing::warn!(%build_id, error = format!("{e:#}"), "substitute: output on no upstream; SubstituteUnavailable");
        BuildError::substitute_unavailable(e)
    } else if e.chain().any(|c| c.is::<UpstreamNarInfoMissingNarHash>()) {
        tracing::warn!(%build_id, error = format!("{e:#}"), "substitute: upstream response has no NAR hash -> SubstituteUnavailable");
        BuildError::substitute_unavailable(e)
    } else if let Some(mi) = e.chain().find_map(|c| c.downcast_ref::<MissingInputs>()) {
        tracing::warn!(%build_id, error = format!("{e:#}"), "substitute: advertised NAR object missing; InputsUnavailable");
        BuildError::inputs_unavailable(mi.0.clone(), e)
    } else if let Some(NarSizeOrHashMismatch { expected, .. }) =
        e.chain().find_map(|c| c.downcast_ref())
    {
        tracing::warn!(%build_id, error = format!("{e:#}"), "substitute: NAR does not match its nar_hash or nar_size (InputsUnavailable)");
        BuildError::inputs_unavailable(vec![expected.store_path.clone()], e)
    } else {
        tracing::warn!(%build_id, error = format!("{e:#}"), "substitute failed transiently; retrying without escalating");
        BuildError::transient(e)
    }
}

pub(super) fn classify_download_failure(build_id: &str, e: anyhow::Error) -> BuildError {
    use crate::executor::download::{FixedOutputMismatch, UnsupportedFetch};
    use crate::proto::progress::BodyTooLargeError;

    if e.chain().any(|c| {
        c.is::<FixedOutputMismatch>()
            || c.is::<UnsupportedFetch>()
            || c.is::<BodyTooLargeError>()
            || c.is::<DestinationUrlRejectedError>()
    }) {
        tracing::warn!(%build_id, error = %e, "download: not retryable");
        return BuildError::permanent(e);
    }
    if let Some(mi) = e.chain().find_map(|c| c.downcast_ref::<MissingInputs>()) {
        tracing::warn!(%build_id, error = %e, "download: the .drv is not in our cache; InputsUnavailable");
        return BuildError::inputs_unavailable(mi.0.clone(), e);
    }

    tracing::warn!(%build_id, error = %e, "download failed transiently; retrying");
    BuildError::transient(e)
}

pub(super) fn classify_upload_build_failure(build_id: &str, e: anyhow::Error) -> BuildError {
    if e.chain()
        .any(|c| c.is::<SharedDownloadError>() || c.is::<NarSizeOrHashMismatch>())
    {
        classify_substitute_failure(build_id, e)
    } else {
        classify_upload_failure(e)
    }
}

pub(super) fn classify_upload_failure(e: anyhow::Error) -> BuildError {
    if e.chain().any(|c| c.is::<JobAborted>()) {
        BuildError::new(BuildFailureKind::Aborted, e)
    } else if e.chain().any(|c| c.is::<CacheFullRefusal>()) {
        BuildError::new(BuildFailureKind::CacheFull, e)
    } else {
        BuildError::transient(e)
    }
}

pub(crate) fn wire_failure(e: &anyhow::Error) -> (BuildFailureKind, Vec<String>) {
    classify_job_failure(e).unwrap_or_else(|| {
        tracing::warn!(error = %format!("{e:#}"), "unclassified job error reported as Permanent");
        (BuildFailureKind::Permanent, Vec::new())
    })
}

pub(crate) fn classify_job_failure(e: &anyhow::Error) -> Option<(BuildFailureKind, Vec<String>)> {
    if let Some(c) = e.chain().find_map(|s| s.downcast_ref::<CorruptEvalCache>()) {
        return Some((
            BuildFailureKind::CorruptEvalCache,
            vec![c.fingerprint.clone()],
        ));
    }
    if e.chain().any(|s| s.is::<JobAborted>()) {
        return Some((BuildFailureKind::Aborted, Vec::new()));
    }
    if e.chain().any(|s| s.is::<WriterUnavailable>())
        || e.is::<Unresponsive>()
        || e.is::<EvalWorkerCrash>()
    {
        return Some((BuildFailureKind::Transient, Vec::new()));
    }
    match e.downcast_ref::<BuildError>() {
        Some(be) => Some((be.kind, be.missing_paths.clone())),
        None => (is_worker_disk_error(e) || gradient_sources::is_retryable_fetch_error(e))
            .then(|| (BuildFailureKind::Transient, Vec::new())),
    }
}

pub(crate) fn failure_metrics(e: &anyhow::Error) -> Option<BuildMetrics> {
    e.downcast_ref::<BuildError>()
        .and_then(|be| be.metrics.as_deref().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_of_a_job_is_a_permanent_failure_with_its_message() {
        let failed = run_job_catching_panic::<()>(async { panic!("index {} is gone", 3) })
            .await
            .unwrap_err();

        assert_eq!(
            failed.to_string(),
            "the worker hit an internal error: index 3 is gone"
        );
        assert_eq!(wire_failure(&failed).0, BuildFailureKind::Permanent);
    }

    #[test]
    fn a_full_disk_of_the_worker_is_a_transient_failure() {
        let disk_full = anyhow::Error::from(std::io::Error::from_raw_os_error(28))
            .context("write the flake source");
        assert_eq!(wire_failure(&disk_full).0, BuildFailureKind::Transient);

        let syntax = anyhow!("syntax error, unexpected end of file");
        assert_eq!(wire_failure(&syntax).0, BuildFailureKind::Permanent);
    }

    #[test]
    fn classify_and_looks_like_oom() {
        assert_eq!(
            classify_build_error(
                "gcc: fatal error: Killed signal terminated program cc1plus",
                None
            ),
            BuildFailureKind::Transient
        );
        assert_eq!(
            classify_build_error("error: undefined reference to `foo'", None),
            BuildFailureKind::Permanent
        );
        assert!(looks_like_oom("Cannot allocate memory"));
        assert!(looks_like_oom("Killed"));
        assert!(looks_like_oom("oom-killer: invoked"));
        assert!(!looks_like_oom("error: undefined reference to `foo'"));
    }

    #[test]
    fn upload_to_cache_hint_names_the_exact_commands() {
        for (hash_method, command) in [
            ("sha256", "nix-store --add-fixed sha256 sdk"),
            ("r:sha256", "nix-store --add-fixed --recursive sha256 sdk"),
            (
                "git:sha1",
                "nix --extra-experimental-features 'nix-command git-hashing' store add --mode git --hash-algo sha1 sdk",
            ),
        ] {
            let hint = upload_to_cache_hint(&FileToAddByHand {
                store_path: "/nix/store/abc-sdk",
                file_name: "sdk",
                hash_method: hash_method.parse().unwrap(),
            });
            assert!(hint.contains(&format!("\n  {command}\n")), "{hint}");
            assert!(hint.contains("\n  gradient cache upload <CACHE> /nix/store/abc-sdk\n"));
        }
    }

    #[test]
    fn the_daemon_oom_count_overrides_the_message() {
        let make_failure =
            "Cannot build '/nix/store/x-git.drv'.\nReason: builder failed with exit code 2.";
        assert_eq!(
            classify_build_error(make_failure, Some(0)),
            BuildFailureKind::Permanent,
            "a make failure without an OOM kill must not be retried"
        );
        assert_eq!(
            classify_build_error("error: undefined reference to `foo'", Some(1)),
            BuildFailureKind::Transient,
            "a counted OOM kill stays retryable whatever the message"
        );
    }

    #[test]
    fn an_externally_killed_builder_is_transient_but_a_crashing_builder_is_permanent() {
        for signal in [
            "1 (Hangup)",
            "2 (Interrupt)",
            "9 (Killed)",
            "15 (Terminated)",
        ] {
            let msg = format!(
                "Cannot build '/nix/store/x-y.drv'.\nReason: builder failed due to signal {signal}."
            );
            assert_eq!(
                classify_build_error(&msg, Some(0)),
                BuildFailureKind::Transient,
                "{msg}"
            );
        }
        for signal in ["6 (Aborted)", "11 (Segmentation fault)"] {
            let msg =
                format!("error: builder for '/nix/store/x-y.drv' failed due to signal {signal}");
            assert_eq!(
                classify_build_error(&msg, Some(0)),
                BuildFailureKind::Permanent,
                "{msg}"
            );
        }
    }

    #[test]
    fn an_exit_code_alone_stays_permanent() {
        for msg in [
            "error: builder for '/nix/store/x-y.drv' failed with exit code 2",
            "Cannot build '/nix/store/x-y.drv'.\nReason: builder failed with exit code 2.\nOutput paths:\n  /nix/store/z-y",
            "error: builder for '/nix/store/x-y.drv' failed with exit code 25",
            "error: builder for '/nix/store/x-y-1.2.drv' failed with exit code 1",
            "make: *** [Makefile:42: all] Error 2",
        ] {
            assert_eq!(
                classify_build_error(msg, None),
                BuildFailureKind::Permanent,
                "a deterministic failure must not be retried: {msg}"
            );
        }
    }

    #[test]
    fn a_long_log_reads_only_its_header_and_its_tail() {
        let filler = "compiling foo-1.0\n".repeat(60_000);

        let tail = format!("{filler}gcc: fatal error: Killed\n");
        assert!(looks_like_oom(&tail), "the diagnosis sits in the tail");

        let head = format!("error: cannot connect to daemon\n{filler}");
        assert!(
            looks_like_infra_failure(&head),
            "the daemon header counts as well"
        );

        let mut lines: Vec<String> = (0..60_000).map(|i| format!("compiling foo-{i}")).collect();
        lines[1_000] = "Killed".to_string();
        assert!(
            !looks_like_oom(&lines.join("\n")),
            "a signature between the header and the tail is out of the window"
        );
    }

    #[test]
    fn a_store_or_daemon_error_is_transient_not_permanent() {
        for msg in [
            "error: path '/nix/store/p59cz-coreutils-9.11.tar.xz' is not valid",
            "error: path '/nix/store/abc-foo' does not exist in the store",
            "error: cannot connect to daemon at '/nix/var/nix/daemon-socket/socket'",
            "error: writing to file: No space left on device",
            "error: unexpected end-of-file",
            "error: reading from file: Input/output error",
            "error: connection reset by peer",
        ] {
            assert_eq!(
                classify_build_error(msg, None),
                BuildFailureKind::Transient,
                "infrastructure failure must stay retryable: {msg}"
            );
        }
    }

    #[test]
    fn ansi_coloured_daemon_errors_are_still_recognised() {
        let coloured = "build failed: \u{1b}[31;1merror:\u{1b}[0m path \
             '\u{1b}[35;1m/nix/store/p59cz-coreutils-9.11.tar.xz\u{1b}[0m' is not valid";
        assert_eq!(
            classify_build_error(coloured, None),
            BuildFailureKind::Transient
        );
    }

    #[test]
    fn genuine_build_errors_stay_permanent() {
        for msg in [
            "error: undefined reference to `foo'",
            "error: test suite failed with exit code 1",
            "make: *** [Makefile:42: all] Error 2",
        ] {
            assert_eq!(
                classify_build_error(msg, None),
                BuildFailureKind::Permanent,
                "deterministic build failure must not be retried: {msg}"
            );
        }
    }

    #[test]
    fn wire_failure_downcasts_build_error() {
        let be = BuildError::inputs_unavailable(
            vec!["/nix/store/x-y".into()],
            anyhow::anyhow!("missing"),
        );
        let e: anyhow::Error = be.into();
        let (kind, missing) = wire_failure(&e);
        assert_eq!(kind, BuildFailureKind::InputsUnavailable);
        assert_eq!(missing, vec!["/nix/store/x-y".to_owned()]);
    }

    #[test]
    fn a_failed_build_reports_the_metrics_of_its_attempt() {
        let metrics = BuildMetrics {
            peak_ram_mb: Some(7_000),
            oom_killed: true,
            ..Default::default()
        };
        let e: anyhow::Error = BuildError::transient(anyhow::anyhow!("Killed"))
            .with_metrics(metrics.clone())
            .into();
        assert_eq!(failure_metrics(&e), Some(metrics));
        assert_eq!(failure_metrics(&anyhow::anyhow!("eval failed")), None);
    }

    #[test]
    fn wire_failure_maps_corrupt_eval_cache_with_fingerprint() {
        let e = anyhow::Error::new(CorruptEvalCache {
            fingerprint: "abc123".into(),
        })
        .context("evaluate flake");
        let (kind, missing) = wire_failure(&e);
        assert_eq!(kind, BuildFailureKind::CorruptEvalCache);
        assert_eq!(
            missing,
            vec!["abc123".to_owned()],
            "the fingerprint rides missing_paths so the server can purge the blob"
        );
    }

    #[test]
    fn an_abort_is_reported_as_aborted_not_permanent() {
        let from_build: anyhow::Error = BuildError::aborted("/nix/store/x.drv").into();
        assert_eq!(wire_failure(&from_build).0, BuildFailureKind::Aborted);

        let from_checkpoint = anyhow::Error::new(JobAborted("job aborted by server".into()))
            .context("compress and push NARs");
        assert_eq!(wire_failure(&from_checkpoint).0, BuildFailureKind::Aborted);
    }

    #[test]
    fn a_severed_server_connection_is_transient() {
        let e = anyhow::Error::new(WriterUnavailable).context("send build log");
        assert_eq!(wire_failure(&e).0, BuildFailureKind::Transient);
    }

    #[test]
    fn an_unresponsive_server_or_store_is_transient() {
        let e = anyhow::anyhow!("error sending request")
            .context(Unresponsive)
            .context("object PUT gave up after 6 attempt(s)");
        assert_eq!(wire_failure(&e).0, BuildFailureKind::Transient);
    }

    #[test]
    fn a_full_cache_refusal_is_cache_full_and_other_upload_errors_are_transient() {
        let refused = anyhow::Error::new(CacheFullRefusal {
            object: gradient_wire::types::UploadObject::Nar {
                store_path: "/nix/store/x".into(),
            },
            reason: "no space".into(),
        })
        .context("compress and push NARs");
        assert_eq!(
            classify_upload_failure(refused).kind,
            BuildFailureKind::CacheFull
        );
        let lost = anyhow::anyhow!("connection reset").context("compress and push NARs");
        assert_eq!(
            classify_upload_failure(lost).kind,
            BuildFailureKind::Transient
        );
        let aborted = anyhow::Error::new(JobAborted("job aborted by server".into()))
            .context("compress and push NARs");
        assert_eq!(
            classify_upload_failure(aborted).kind,
            BuildFailureKind::Aborted
        );
    }

    #[test]
    fn a_crashed_evaluator_is_transient() {
        let killed = anyhow::Error::new(EvalWorkerCrash("signal: 9 (SIGKILL)".into()))
            .context("plan the evaluation");
        assert_eq!(wire_failure(&killed).0, BuildFailureKind::Transient);

        let not_started = anyhow::anyhow!("handshake timed out")
            .context(EvalWorkerCrash("spawn fresh eval worker".into()))
            .context("plan the evaluation");
        assert_eq!(wire_failure(&not_started).0, BuildFailureKind::Transient);
    }

    #[test]
    fn wire_failure_unclassified_is_explicit_permanent() {
        let e = anyhow::anyhow!("some plumbing exploded");
        let (kind, missing) = wire_failure(&e);
        assert_eq!(kind, BuildFailureKind::Permanent);
        assert!(missing.is_empty());
    }

    #[test]
    fn prefetch_missing_inputs_carries_paths() {
        let e = anyhow::Error::new(crate::proto::prefetch::MissingInputs(vec![
            "/nix/store/a-b".into(),
        ]));
        let be = classify_prefetch_error("b1", e);
        assert_eq!(be.kind, BuildFailureKind::InputsUnavailable);
        assert_eq!(be.missing_paths, vec!["/nix/store/a-b".to_owned()]);
    }

    #[test]
    fn a_substitute_404_is_inputs_unavailable() {
        let e = anyhow::Error::new(crate::proto::prefetch::MissingInputs(vec![
            "/nix/store/a-b".into(),
        ]))
        .context("download upstream NAR");
        let be = classify_substitute_failure("b1", e);
        assert_eq!(be.kind, BuildFailureKind::InputsUnavailable);
        assert_eq!(be.missing_paths, vec!["/nix/store/a-b".to_owned()]);
    }

    #[test]
    fn a_corrupt_nar_is_inputs_unavailable_in_prefetch_and_substitute() {
        use gradient_worker_client::nar_send_compressed::ExpectedUploadedNar;
        let store_path = "/nix/store/a-b".to_owned();
        let in_prefetch = anyhow::Error::new(CorruptCachedNar(store_path.clone()));
        let in_substitute = anyhow::Error::new(NarSizeOrHashMismatch {
            expected: ExpectedUploadedNar {
                store_path,
                nar_hash: String::new(),
                nar_size: 0,
            },
            measured_size: 1,
            measured_hash: None,
        });

        for be in [
            classify_prefetch_error("b1", in_prefetch.context("verify NAR")),
            classify_upload_build_failure("b1", in_substitute.context("compress NAR")),
        ] {
            assert_eq!(be.kind, BuildFailureKind::InputsUnavailable);
            assert_eq!(be.missing_paths, vec!["/nix/store/a-b".to_owned()]);
        }
    }

    #[test]
    fn substitute_wrapped_and_transient_classification() {
        use crate::proto::prefetch::SubstituteNotOnUpstream;

        let wrapped = classify_substitute_failure(
            "b",
            anyhow::Error::new(SubstituteNotOnUpstream("/nix/store/p".into()))
                .context("passthrough"),
        );
        assert!(matches!(
            wrapped.kind,
            BuildFailureKind::SubstituteUnavailable
        ));

        let timeout = classify_substitute_failure("b", anyhow::anyhow!("operation timed out"));
        assert!(matches!(timeout.kind, BuildFailureKind::Transient));
    }
}
