/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::download::human_size;
use crate::commands::mcp_command_run_decisions::{
    McpToolCommandPermission::McpToolMayRunCommand, NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES,
};
use crate::commands::poll_evaluation_until_finished::{GRADIENT_WAIT_MAX_SECONDS, WATCH_POLL};
use crate::download_file_path_and_write::{
    checked_file_path_in_directory_from_server_file_name, write_files_all_or_none,
};
use crate::error::{CliError, FileAction};
use crate::input::{client_from_config, selected_task};
use crate::output::{ExitKind, Output};
use crate::signature_check::{SignatureCheckFailure, verify_file_signature};
use crate::tui::watch::eval_is_terminal;
use clap::{Args, Subcommand, ValueEnum};
use connector::api::{
    EvaluationId, EvaluationStatus, OpenQuestion, OpenQuestionKind, PackageRow, ProductResponse,
    PublishSbomRequest, PublishedSbom, ReleaseProduct, ReleaseRequest, ReleaseState,
    ReleaseSummary, SuggestedAnswer,
};
use connector::task_evaluation_build_reference_parser::TaskOrEvaluationReference;
use connector::{Client, ConnectorError, DownloadedBinaryFile};
use git2::{ErrorCode, Repository};
use gradient_wildcard::version_from_tag;
use serde::Serialize;
use serde_json::Value;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::Instant;

const NEXT_RELEASE: &str = "next";
const FULL_COMMIT_HASH_LENGTH: usize = 40;
const PUBLISH_RETRY_COUNT_ON_RELEASE_CHANGE: usize = 3;
const OPEN_QUESTION_LIST_LIMIT: usize = 20;
const MAX_PRINTED_NAMES: usize = 10;

#[derive(Args, Debug)]
pub struct WaitArgs {
    /// Wait until the release or its build is ready
    #[arg(long)]
    wait: bool,
    /// End the wait after this number of seconds and exit with 7
    #[arg(
        long,
        value_name = "SECONDS",
        requires = "wait",
        default_value_t = 3600
    )]
    timeout: u64,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SbomFormat {
    Cyclonedx,
    Spdx,
}

impl SbomFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cyclonedx => "cyclonedx",
            Self::Spdx => "spdx",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List the products of the selected task with their releases and the state of each SBOM
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Create a release from the build of one commit. Exit with code 0 on release creation or on an existing release for this commit. The server may still be reading the packages then. Exit with code 1 on failure, for an unknown product, or for a release built from another commit. Exit with code 7 without a completed evaluation for the commit.
    #[command(add = McpToolMayRunCommand)]
    Create {
        /// Product name
        product: String,
        /// Version of the release, such as `2.5.0`, or its Git tag, such as `v2.5.0`
        version: String,
        /// The commit to build the release from. Default: `HEAD` of the Git checkout in the current directory.
        #[arg(long, value_name = "SHA")]
        commit: Option<String>,
        /// Use this evaluation instead of the newest evaluation of the commit
        #[arg(long, value_name = "EVALUATION", conflicts_with = "commit")]
        evaluation: Option<TaskOrEvaluationReference>,
        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Show whether a release SBOM is complete and list unresolved questions. Exit 0 for a complete SBOM, a published SBOM with no later changes and a published SBOM whose build was deleted. Exit 1 on failure. Exit 6 for unresolved questions or unknown packages. Exit 7 when the release doesn't exist yet or the server hasn't finished reading packages or lock files. Exit codes 1 and 7 also apply to a published SBOM when the server must read packages again.
    #[command(add = McpToolMayRunCommand)]
    Status {
        /// Product name
        product: String,
        /// Version of the release, its Git tag, or `next` for the newest build of the branch
        version: String,
        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Publish the SBOM for a release. Exit with 0 for a successful publish or no changes from the last publish. Exit with 1 on failure. Exit with 6 for unresolved questions or a release where the server can't identify every package. Exit with 7 for a missing release or an incomplete server read of the packages.
    #[command(add = McpToolMayRunCommand)]
    Publish {
        /// Product name
        product: String,
        /// Version of the release, such as `2.5.0`, or its Git tag, such as `v2.5.0`
        version: String,
        /// The commit to build the release from. Default: `HEAD` of the Git checkout in the current directory.
        #[arg(long, value_name = "SHA")]
        commit: Option<String>,
        #[command(flatten)]
        wait: WaitArgs,
        /// Publish despite open questions. Customers see this reason in the SBOM.
        #[arg(long, value_name = "REASON")]
        allow_missing: Option<String>,
    },
    /// Save the published SBOM of a release and its signature in the current directory
    #[command(add = NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES)]
    Download {
        /// Product name
        product: String,
        /// Version of the release, its Git tag, or `next` for the newest build of the branch
        version: String,
        /// File format of the SBOM
        #[arg(long, value_enum)]
        format: SbomFormat,
        /// Save the current SBOM without a signature instead of the published SBOM of the release
        #[arg(long)]
        draft: bool,
        /// Replace existing files with the same names
        #[arg(long)]
        replace_existing: bool,
    },
    /// Check the signature of an SBOM file without a connection to the server
    #[command(add = NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES)]
    Verify {
        /// SBOM file
        file: PathBuf,
        /// Signature file from the same download
        signature_file: PathBuf,
        /// Public key of the manufacturer in the format `name:base64`
        #[arg(long, value_name = "NAME:BASE64")]
        key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPossibility {
    CanSucceed,
    CanSucceedIfHostKnown,
    CannotSucceed,
}

struct ExitError {
    kind: ExitKind,
    message: String,
    retry: RetryPossibility,
}

impl ExitError {
    fn new(kind: ExitKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry: RetryPossibility::CannotSucceed,
        }
    }

    fn exit_release_not_ready(message: impl Into<String>) -> Self {
        Self {
            retry: RetryPossibility::CanSucceed,
            ..Self::new(ExitKind::SbomStillReading, message)
        }
    }
}

impl From<CliError> for ExitError {
    fn from(error: CliError) -> Self {
        Self::new(error.exit_kind(), error.to_string())
    }
}

impl From<ConnectorError> for ExitError {
    fn from(error: ConnectorError) -> Self {
        let retry = if error.is_host_not_found() {
            RetryPossibility::CanSucceedIfHostKnown
        } else if !error.is_transient() || error.is_tls_failure() {
            RetryPossibility::CannotSucceed
        } else {
            RetryPossibility::CanSucceed
        };
        Self {
            retry,
            ..CliError::Api(error).into()
        }
    }
}

enum CommitScope {
    NewestEvaluationOfCommit(String),
    Evaluation {
        reference: TaskOrEvaluationReference,
        found_evaluation_id: OnceCell<String>,
    },
}

#[derive(Serialize)]
struct SbomStatus {
    release: ReleaseSummary,
    questions: Vec<OpenQuestion>,
    #[serde(skip)]
    packages: Vec<PackageRow>,
}

impl SbomStatus {
    fn is_complete(&self) -> bool {
        let state = &self.release.state;
        self.questions.is_empty()
            && matches!(state, ReleaseState::Ready { .. })
            && !release_ready_with_unknown_packages(state)
    }

    fn is_unpublished_incomplete(&self) -> bool {
        (!self.questions.is_empty() || release_ready_with_unknown_packages(&self.release.state))
            && (self.release.published.is_none() || self.release.changed_since_published)
    }
}

pub async fn handle(cmd: Commands, out: Output) {
    let result = match cmd {
        Commands::List => list_products_and_releases(out).await,
        Commands::Create {
            product,
            version,
            commit,
            evaluation,
            wait,
        } => create_and_print_release(product, version, commit, evaluation, &wait, out).await,
        Commands::Status {
            product,
            version,
            wait,
        } => print_status(product, version, &wait, out).await,
        Commands::Publish {
            product,
            version,
            commit,
            wait,
            allow_missing,
        } => publish_command(product, version, commit, allow_missing, &wait, out).await,
        Commands::Download {
            product,
            version,
            format,
            draft,
            replace_existing,
        } => {
            NamedTarget::new(product, version, out)
                .download_sbom(format, draft, replace_existing)
                .await
        }
        Commands::Verify {
            file,
            signature_file,
            key,
        } => verify_sbom_files(&file, &signature_file, &key, out),
    };
    result.unwrap_or_else(|e| out.err(e.kind, e.message));
}

async fn list_products_and_releases(out: Output) -> Result<(), ExitError> {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let listed = client.sbom().list_task_products(&project, &task).await?;
    out.ok(&listed);
    if listed.products.is_empty() {
        out.human(
            "The task has no products yet. Create the first product on the SBOM page of the task in the web interface.",
        );
    }
    for product in &listed.products {
        out.human(&product.name);
        for release in &product.releases {
            let mut state = format_release_state(&release.state);
            if let Some(published) = &release.published {
                state = format!("{state}, published ({})", published.document_version);
            }
            let commit = release.commit.as_deref().unwrap_or_default();
            out.human(format!(
                "  {:<16} {:<8} {state}",
                release.version.as_deref().unwrap_or(NEXT_RELEASE),
                commit.get(..8).unwrap_or(commit),
            ));
        }
    }
    for building in &listed.building_tags {
        out.human(format!(
            "The build for tag {} hasn't finished yet.",
            building.tag
        ));
    }
    Ok(())
}

async fn create_and_print_release(
    product: String,
    version: String,
    commit: Option<String>,
    evaluation: Option<TaskOrEvaluationReference>,
    wait: &WaitArgs,
    out: Output,
) -> Result<(), ExitError> {
    reject_next_as_version(&version)?;
    let target = NamedTarget::new(product, version, out);
    let scope = match evaluation {
        Some(reference) => CommitScope::Evaluation {
            reference,
            found_evaluation_id: OnceCell::new(),
        },
        None => CommitScope::NewestEvaluationOfCommit(resolve_commit_hash(commit)?),
    };
    let (release, is_new) = wait_for_final_status(wait, &target.server_answered, out, async || {
        target.check_release(&scope).await
    })
    .await?;
    out.ok(&release);
    let phrase = target.release_phrase();
    out.human(if is_new {
        format!("Created release {phrase}. Check its SBOM with `gradient sbom status {phrase}`.")
    } else {
        format!(
            "Release {phrase} already existed for this commit. Check the SBOM at `gradient sbom status {phrase}`."
        )
    });
    Ok(())
}

async fn print_status(
    product: String,
    version: String,
    wait: &WaitArgs,
    out: Output,
) -> Result<(), ExitError> {
    let target = NamedTarget::new(product, version, out);
    let status = wait_for_final_status(wait, &target.server_answered, out, async || {
        target.try_read_release_state().await
    })
    .await?;
    out.ok(&status);
    let release = &status.release;
    let state = if status.is_complete() {
        "complete".to_owned()
    } else {
        format_release_state(&release.state)
    };
    out.human(format!("{}: {state}", target.release_phrase()));
    if release.state == ReleaseState::BuildRemoved {
        out.human(
            "Cleanup removed the build, so the count of open questions and unknown packages is unavailable.",
        );
    } else if release_ready_with_unknown_packages(&release.state) {
        out.human(unknown_packages_note(&status.questions));
    }
    if let Some(published) = &release.published {
        out.human(format!(
            "published ({}) {}",
            published.document_version, published.published_at
        ));
    }
    if let Some(failed) = &release.failed_newest_commit {
        out.human(format!(
            "The newest build of commit {} is not in this SBOM, because reading its packages failed: {}",
            failed.commit, failed.message
        ));
    } else if release.uses_older_tag_build {
        out.human(
            "The Git tag of this release moved to another commit and its new build is not in this SBOM.",
        );
    }
    for question in &status.questions {
        out.human(format!(
            "  {}",
            format_open_question(question, &status.packages, &target.product)
        ));
    }
    if status.is_unpublished_incomplete() {
        ExitKind::OpenSbomQuestions.exit_with_code_without_printing();
    }
    Ok(())
}

async fn publish_command(
    product: String,
    version: String,
    commit: Option<String>,
    allow_missing: Option<String>,
    wait: &WaitArgs,
    out: Output,
) -> Result<(), ExitError> {
    reject_next_as_version(&version)?;
    if allow_missing
        .as_deref()
        .is_some_and(|reason| reason.trim().is_empty())
    {
        return Err(CliError::EmptyField("--allow-missing".to_owned()).into());
    }
    let commit = resolve_commit_hash(commit)?;
    let target = NamedTarget::new(product, version, out);
    let (published, is_new) =
        wait_for_final_status(wait, &target.server_answered, out, async || {
            target
                .publish_release_sbom(&commit, allow_missing.as_deref())
                .await
        })
        .await?;
    out.ok(&published);
    let number = published.document_version;
    out.human(if is_new {
        format!(
            "Published SBOM number {number} of {}.",
            target.release_phrase()
        )
    } else {
        format!("Nothing changed since the published SBOM number {number}.")
    });
    Ok(())
}

fn verify_sbom_files(
    file: &Path,
    signature_file: &Path,
    key: &str,
    out: Output,
) -> Result<(), ExitError> {
    let read =
        |path: &Path| std::fs::read(path).map_err(|e| CliError::file(FileAction::Read, path, e));
    let key = verify_file_signature(&read(file)?, &read(signature_file)?, key).map_err(|e| {
        let kind = match e {
            SignatureCheckFailure::InvalidKey => ExitKind::Usage,
            _ => ExitKind::Api,
        };
        ExitError::new(kind, e.to_string())
    })?;
    out.ok(&serde_json::json!({ "verified": true, "key": key }));
    out.human(format!(
        "{} is unchanged since '{key}' signed it.",
        file.display()
    ));
    Ok(())
}

fn reject_next_as_version(version: &str) -> Result<(), ExitError> {
    if version == NEXT_RELEASE {
        return Err(ExitError::new(
            ExitKind::Usage,
            "`next` has no version yet. Pass the version of the release.",
        ));
    }
    Ok(())
}

async fn wait_for_final_status<T>(
    wait: &WaitArgs,
    server_answered: &Cell<bool>,
    out: Output,
    read_result_once: impl AsyncFn() -> Result<T, ExitError>,
) -> Result<T, ExitError> {
    let longest_wait = std::env::var(GRADIENT_WAIT_MAX_SECONDS)
        .ok()
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .filter(|seconds| *seconds < wait.timeout);
    let timeout = longest_wait.unwrap_or(wait.timeout);
    let deadline = Instant::now().checked_add(Duration::from_secs(timeout));
    let mut shown_reason = None;
    loop {
        let error = match read_result_once().await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let can_succeed = match error.retry {
            RetryPossibility::CanSucceed => true,
            RetryPossibility::CanSucceedIfHostKnown => server_answered.get(),
            RetryPossibility::CannotSucceed => false,
        };
        if !wait.wait || !can_succeed {
            return Err(error);
        }
        let reason = error.message;
        let left = deadline.map_or(WATCH_POLL, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            let mut message = format!("{reason}\nThe wait ended after {timeout} seconds.");
            if longest_wait.is_some() {
                message += " Commands of the MCP server can't wait longer. Run the same command again to continue the wait.";
            }
            return Err(ExitError::exit_release_not_ready(message));
        }
        if shown_reason.as_ref() != Some(&reason) {
            out.progress(&reason);
            shown_reason = Some(reason);
        }
        tokio::time::sleep(left.min(WATCH_POLL)).await;
    }
}

struct NamedTarget {
    client: Client,
    project: String,
    task: String,
    product: String,
    version: String,
    out: Output,
    server_answered: Cell<bool>,
}

impl NamedTarget {
    fn new(product: String, version: String, out: Output) -> Self {
        let (project, task) = selected_task(out);
        Self {
            client: client_from_config(out),
            project,
            task,
            product,
            version,
            out,
            server_answered: Cell::new(false),
        }
    }

    fn release_phrase(&self) -> String {
        format!("{} {}", self.product, self.version)
    }

    async fn find_release(
        &self,
    ) -> Result<(ProductResponse, Result<ReleaseSummary, ExitError>), ExitError> {
        let listed = self
            .client
            .sbom()
            .list_task_products(&self.project, &self.task)
            .await;
        if matches!(listed, Ok(_) | Err(ConnectorError::Api { .. })) {
            self.server_answered.set(true);
        }
        let mut listed = listed?;
        let Some(product) = listed
            .products
            .iter()
            .position(|product| product.name == self.product)
            .map(|at| listed.products.swap_remove(at))
        else {
            let names: Vec<&str> = listed.products.iter().map(|p| p.name.as_str()).collect();
            return Err(self.product_not_found_error(&names));
        };
        if let Some(release) = self.find_release_by_name(&product).await? {
            return Ok((product, Ok(release)));
        }
        if self.version == NEXT_RELEASE {
            let missing = match product.next_release_branch {
                Some(_) => ExitError::exit_release_not_ready(format!(
                    "The next release of '{}' does not exist yet.",
                    self.product
                )),
                None => ExitError::new(
                    ExitKind::Api,
                    format!(
                        "'{}' has no next release. Set a branch for the next release in the product settings.",
                        self.product
                    ),
                ),
            };
            return Ok((product, Err(missing)));
        }
        let mut reason = format!(
            "Release {} of '{}' does not exist yet.",
            self.version, self.product
        );
        let version = version_from_tag(&self.version, &product.tag_patterns);
        if let Some(building) = listed
            .building_tags
            .iter()
            .find(|b| version_from_tag(&b.tag, &product.tag_patterns) == version)
        {
            reason = format!(
                "{reason} The build for tag {} hasn't finished yet.",
                building.tag
            );
        }
        Ok((product, Err(ExitError::exit_release_not_ready(reason))))
    }

    fn product_not_found_error(&self, names: &[&str]) -> ExitError {
        let Self {
            project,
            task,
            product: name,
            ..
        } = self;
        ExitError::new(
            ExitKind::Api,
            if names.is_empty() {
                format!(
                    "Product '{name}' does not exist and task '{project}/{task}' has no products yet."
                )
            } else {
                format!(
                    "Product '{name}' does not exist in task '{project}/{task}'. Products of the task: {}.",
                    names.join(", ")
                )
            },
        )
    }

    async fn find_release_by_name(
        &self,
        product: &ProductResponse,
    ) -> Result<Option<ReleaseSummary>, ConnectorError> {
        if self.version == NEXT_RELEASE {
            let mut releases = product.releases.iter();
            return Ok(releases.find(|r| r.version.is_none()).cloned());
        }
        let find = |releases: &[ReleaseSummary]| {
            find_release_by_version_or_tag(releases, &self.version, &product.tag_patterns).cloned()
        };
        if let Some(release) = find(&product.releases) {
            return Ok(Some(release));
        }
        let mut more_releases = product.more_releases;
        let mut last_id: Option<String> = None;
        while more_releases {
            let page = self
                .client
                .sbom()
                .list_older_releases(&product.id.to_string(), last_id.as_deref())
                .await?;
            if let Some(release) = find(&page.releases) {
                return Ok(Some(release));
            }
            last_id = page.releases.last().map(|release| release.id.to_string());
            more_releases = page.more_releases && last_id.is_some();
        }
        Ok(None)
    }

    fn release_state_result(&self, state: &ReleaseState) -> Result<(), ExitError> {
        let message = format!("{}: {}", self.release_phrase(), format_release_state(state));
        match state {
            ReleaseState::Ready { .. } => Ok(()),
            ReleaseState::NoFinishedBuild
            | ReleaseState::Waiting { .. }
            | ReleaseState::Reading { .. } => Err(ExitError::exit_release_not_ready(message)),
            ReleaseState::Failed { .. } | ReleaseState::BuildRemoved => {
                Err(ExitError::new(ExitKind::Api, message))
            }
        }
    }

    fn other_commit_release_message(&self, release: &ReleaseSummary, expected: &str) -> String {
        let phrase = self.release_phrase();
        match release.commit.as_deref() {
            None => format!("{phrase} has no build any more, so its commit is unknown."),
            Some(found) if release.published.is_some() => format!(
                "{phrase} already published from commit {found}, not from {expected}. Use a different version for the new commit."
            ),
            Some(found) if release.git_tag_name.is_none() => format!(
                "The manual build for {phrase} used commit {found}, not {expected}. Change the release build in the web interface or use another version."
            ),
            Some(found) => {
                format!("The build of {phrase} used commit {found}, not {expected}.")
            }
        }
    }

    fn ensure_release_commit_matches(
        &self,
        release: ReleaseSummary,
        commit: &str,
    ) -> Result<ReleaseSummary, ExitError> {
        if release.commit.as_deref() == Some(commit) {
            return Ok(release);
        }
        Err(ExitError::new(
            ExitKind::Api,
            self.other_commit_release_message(&release, commit),
        ))
    }

    async fn check_release(
        &self,
        scope: &CommitScope,
    ) -> Result<(ReleaseSummary, bool), ExitError> {
        let (product, found) = self.find_release().await?;
        let (commit, chosen_evaluation) = match scope {
            CommitScope::Evaluation {
                reference,
                found_evaluation_id,
            } => {
                let id = found_evaluation_id
                    .get_or_try_init(|| reference.get_evaluation_uuid(&self.client))
                    .await;
                let id = id.map_err(|error| match error {
                    ConnectorError::InvalidTaskEvaluationOrBuildArgument(reason) => {
                        ExitError::exit_release_not_ready(reason)
                    }
                    error => error.into(),
                })?;
                let evaluation = self.client.evals().get(id).await?;
                (evaluation.commit.clone(), Some(evaluation))
            }
            CommitScope::NewestEvaluationOfCommit(commit) => (commit.clone(), None),
        };
        if let Ok(existing) = found {
            let existing = self.ensure_release_commit_matches(existing, &commit)?;
            return Ok((existing, false));
        }
        let evaluation = match chosen_evaluation {
            Some(evaluation) if evaluation.status == EvaluationStatus::Aborted => {
                return Err(ExitError::new(
                    ExitKind::Api,
                    format!(
                        "Evaluation {} aborted. Select a completed evaluation.",
                        evaluation.id
                    ),
                ));
            }
            Some(evaluation) => {
                finished_evaluation_id_or_reason(evaluation.id, &commit, evaluation.status)?
            }
            None => self.latest_release_evaluation(&commit).await?,
        };
        let request = ReleaseRequest {
            product: ReleaseProduct::Existing(product.id),
            version: version_from_tag(&self.version, &product.tag_patterns),
            evaluation,
            packages: product.packages,
        };
        let created = self
            .client
            .sbom()
            .create_release(&self.project, &self.task, &request)
            .await;
        let existing = match &created {
            Err(ConnectorError::Api {
                machine_readable_parts,
                ..
            }) => machine_readable_parts.existing_release,
            _ => None,
        };
        let Some(existing) = existing else {
            return Ok((created?, true));
        };
        let existing = self
            .client
            .sbom()
            .get_release_summary(&existing.to_string())
            .await?;
        let existing = self.ensure_release_commit_matches(existing, &commit)?;
        Ok((existing, false))
    }

    async fn latest_release_evaluation(&self, commit: &str) -> Result<EvaluationId, ExitError> {
        let evaluations = self
            .client
            .tasks()
            .list_release_ready_task_evaluations_at_commit(&self.project, &self.task, commit)
            .await?;
        let newest = evaluations
            .iter()
            .filter(|e| e.release_ready && e.status != EvaluationStatus::Aborted)
            .max_by_key(|e| (e.created_at, e.id));
        match newest {
            Some(newest) => finished_evaluation_id_or_reason(newest.id, commit, newest.status),
            None => Err(ExitError::exit_release_not_ready(format!(
                "No evaluation of commit {commit} for task {}/{} can become a release. Cancelled evaluations, pull requests, updates to flake inputs and evaluations without builds don't count.",
                self.project, self.task
            ))),
        }
    }

    async fn try_read_release_state(&self) -> Result<SbomStatus, ExitError> {
        let release = self.find_release().await?.1?;
        if release.state == ReleaseState::BuildRemoved && release.published.is_some() {
            return Ok(SbomStatus {
                release,
                questions: Vec::new(),
                packages: Vec::new(),
            });
        }
        self.release_state_result(&release.state)?;
        let sbom = self
            .client
            .sbom()
            .get_release_sbom(&release.id.to_string())
            .await?;
        self.release_state_result(&sbom.state)?;
        if sbom.packages_being_read {
            return Err(ExitError::exit_release_not_ready(format!(
                "{}: The server does a second read of the packages.",
                self.release_phrase()
            )));
        }
        if !sbom.unread_lock_files.is_empty() {
            return Err(ExitError::exit_release_not_ready(format!(
                "{}: The server hasn't read these lock files yet: {}.",
                self.release_phrase(),
                sbom.unread_lock_files.join(", ")
            )));
        }
        Ok(SbomStatus {
            release: ReleaseSummary {
                state: sbom.state,
                ..release
            },
            questions: sbom.questions,
            packages: sbom.packages,
        })
    }

    async fn publish_release_sbom(
        &self,
        commit: &str,
        reason: Option<&str>,
    ) -> Result<(PublishedSbom, bool), ExitError> {
        let mut retries = 0;
        loop {
            let (product, found) = self.find_release().await?;
            let release = found?;
            if release.commit.as_deref() != Some(commit) {
                return Err(self.other_commit_release_error(&release, commit).await);
            }
            self.release_state_result(&release.state)?;
            let id = release.id.to_string();
            let sbom = self.client.sbom().get_release_sbom(&id).await?;
            self.release_state_result(&sbom.state)?;
            let request = PublishSbomRequest {
                reason: reason.map(str::to_owned),
                commit: Some(commit.to_owned()),
                evaluation: release.evaluation,
                change_key: sbom.change_key,
            };
            let error = match self.client.sbom().publish_release(&id, &request).await {
                Ok(published) => return Ok((published, true)),
                Err(e) => e,
            };
            if error.may_still_run_on_server() {
                if self.is_sbom_published(&release).await.unwrap_or(false)
                    && let Ok(documents) = self.client.sbom().list_published_documents(&id).await
                    && let Some(newest) = documents.into_iter().next()
                {
                    let is_new = release
                        .published
                        .is_none_or(|before| newest.document_version > before.document_version);
                    return Ok((newest, is_new));
                }
                let mut error = ExitError::from(error);
                error.message += "\nThe connection closed before the server responded. The server can still publish the SBOM. Run the same command again to check the result.";
                return Err(error);
            }
            match error.server_error_code() {
                Some("nothing_changed") => {
                    let documents = self.client.sbom().list_published_documents(&id).await?;
                    return match documents.into_iter().next() {
                        Some(newest) => Ok((newest, false)),
                        None => Err(error.into()),
                    };
                }
                Some("publish_reason_required" | "publish_only_complete") => {
                    return Err(self.open_questions_error(&product, &id, &error).await);
                }
                Some("release_still_reading" | "lock_files_not_read") => {
                    return Err(ExitError::exit_release_not_ready(error.to_string()));
                }
                Some("release_changed_meanwhile" | "commit_mismatch") => {
                    if retries == PUBLISH_RETRY_COUNT_ON_RELEASE_CHANGE {
                        return Err(ExitError {
                            retry: RetryPossibility::CanSucceed,
                            ..error.into()
                        });
                    }
                    retries += 1;
                }
                _ => return Err(error.into()),
            }
        }
    }

    async fn is_sbom_published(&self, before: &ReleaseSummary) -> Result<bool, ConnectorError> {
        let release = self
            .client
            .sbom()
            .get_release_summary(&before.id.to_string())
            .await?;
        let number = |release: &ReleaseSummary| {
            release
                .published
                .as_ref()
                .map(|published| published.document_version)
        };
        Ok(release.published.is_some()
            && release.commit == before.commit
            && release.evaluation == before.evaluation
            && (number(&release) > number(before) || !release.changed_since_published))
    }

    async fn other_commit_release_error(
        &self,
        release: &ReleaseSummary,
        commit: &str,
    ) -> ExitError {
        if let Some(failed) = &release.failed_newest_commit
            && failed.commit == commit
        {
            return ExitError::new(
                ExitKind::Api,
                format!(
                    "{}: reading the packages failed: {}",
                    self.release_phrase(),
                    failed.message
                ),
            );
        }
        let message = self.other_commit_release_message(release, commit);
        let follows_tag = release.commit.is_some() && release.git_tag_name.is_some();
        if !follows_tag || release.published.is_some() {
            return ExitError::new(ExitKind::Api, message);
        }
        match self.commit_build_replaced(release, commit).await {
            Ok(false) => ExitError::exit_release_not_ready(message),
            Ok(true) => ExitError::new(
                ExitKind::Api,
                format!(
                    "{} now has a newer build of its Git tag from commit {}. The older build of commit {commit} can't replace it.",
                    self.release_phrase(),
                    release.commit.as_deref().unwrap_or_default(),
                ),
            ),
            Err(error) => error,
        }
    }

    async fn commit_build_replaced(
        &self,
        release: &ReleaseSummary,
        commit: &str,
    ) -> Result<bool, ExitError> {
        let (Some(tag), Some(release_evaluation)) = (&release.git_tag_name, release.evaluation)
        else {
            return Ok(false);
        };
        let evaluations = self
            .client
            .tasks()
            .list_release_ready_task_evaluations_at_commit(&self.project, &self.task, commit)
            .await?;
        let newest_of_tag = evaluations
            .iter()
            .filter(|e| e.git_ref.as_deref().map(tag_name) == Some(tag_name(tag)))
            .map(|e| (e.created_at, e.id))
            .max();
        let Some(newest_of_tag) = newest_of_tag else {
            return Ok(false);
        };
        let of_release = self
            .client
            .evals()
            .get(&release_evaluation.to_string())
            .await?;
        Ok(newest_of_tag < (of_release.created_at, of_release.id))
    }

    async fn open_questions_error(
        &self,
        product: &ProductResponse,
        release: &str,
        error: &ConnectorError,
    ) -> ExitError {
        let only_complete = product.publish_only_when_complete
            || error.server_error_code() == Some("publish_only_complete");
        let sbom = self.client.sbom().get_release_sbom(release).await;
        if let Ok(sbom) = &sbom
            && sbom.questions.is_empty()
            && release_ready_with_unknown_packages(&sbom.state)
        {
            let advice = if only_complete {
                "This product can publish only complete SBOMs."
            } else {
                "To publish the incomplete SBOM, run the command with `--allow-missing <reason>`."
            };
            return ExitError::new(
                ExitKind::OpenSbomQuestions,
                format!("{}\n{advice}", unknown_packages_note(&sbom.questions)),
            );
        }
        let mut lines = vec![error.to_string()];
        if let Ok(sbom) = sbom {
            if release_ready_with_unknown_packages(&sbom.state) {
                lines.push(unknown_packages_note(&sbom.questions).to_owned());
            }
            let questions = sbom.questions.iter().take(OPEN_QUESTION_LIST_LIMIT);
            lines.extend(questions.map(|question| {
                format!(
                    "  {}",
                    format_open_question(question, &sbom.packages, &self.product)
                )
            }));
            if let Some(count) = sbom
                .questions
                .len()
                .checked_sub(OPEN_QUESTION_LIST_LIMIT)
                .filter(|count| *count > 0)
            {
                lines.push(format!(
                    "{count} more open questions. Run `gradient sbom status` to list all of them."
                ));
            }
        }
        lines.push(
            if only_complete {
                "Answer the open questions in the web interface. This product can publish only complete SBOMs."
            } else {
                "Answer the open questions in the web interface, or publish with `--allow-missing <reason>`."
            }
            .to_owned(),
        );
        ExitError::new(ExitKind::OpenSbomQuestions, lines.join("\n"))
    }

    async fn download_sbom(
        &self,
        format: SbomFormat,
        draft: bool,
        replace_existing: bool,
    ) -> Result<(), ExitError> {
        let release = self.find_release().await?.1.map_err(|missing| {
            if draft {
                missing
            } else {
                ExitError::new(ExitKind::Api, missing.message)
            }
        })?;
        if draft {
            let file = self.download_unpublished_sbom(&release, format).await?;
            return self.write_sbom_files_with_replace_check(&file, None, format, replace_existing);
        }
        let id = release.id.to_string();
        let sboms = self.client.sbom();
        let newest = match release.published {
            Some(_) => sboms
                .list_published_documents(&id)
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let Some(newest) = newest else {
            return Err(ExitError::new(
                ExitKind::Api,
                format!(
                    "{} has no published SBOM. Pass `--draft` to save the current SBOM.",
                    self.release_phrase()
                ),
            ));
        };
        let number = newest.document_version;
        let is_signed = match format {
            SbomFormat::Cyclonedx => newest.cyclonedx_signature.is_some(),
            SbomFormat::Spdx => newest.spdx_signature.is_some(),
        };
        let file = sboms
            .download_published_sbom(&id, number, format.as_str())
            .await?;
        let signature = if is_signed {
            let signature = sboms
                .download_published_signature(&id, number, format.as_str())
                .await?;
            Some((signature, newest.public_key.unwrap_or_default()))
        } else {
            None
        };
        if signature.is_none() {
            self.out.progress(
                "This SBOM has no signature. The server had no signing key at publication time.",
            );
        }
        self.write_sbom_files_with_replace_check(&file, signature, format, replace_existing)
    }

    async fn download_unpublished_sbom(
        &self,
        release: &ReleaseSummary,
        format: SbomFormat,
    ) -> Result<DownloadedBinaryFile, ExitError> {
        let id = release.id.to_string();
        let sboms = self.client.sbom();
        self.release_state_result(&release.state)?;
        let error = match sboms.download_draft_sbom(&id, format.as_str()).await {
            Ok(file) => return Ok(file),
            Err(e) => e,
        };
        if error.server_error_code() == Some("conflict") {
            let state = sboms.get_release_summary(&id).await?.state;
            self.release_state_result(&state)?;
        }
        Err(error.into())
    }

    fn write_sbom_files_with_replace_check(
        &self,
        file: &DownloadedBinaryFile,
        signature: Option<(DownloadedBinaryFile, String)>,
        format: SbomFormat,
        replace_existing: bool,
    ) -> Result<(), ExitError> {
        let name = file.suggested_filename.clone().unwrap_or_else(|| {
            format!("{}-{}.{}.json", self.product, self.version, format.as_str())
        });
        let path = checked_file_path_in_directory_from_server_file_name(Path::new(""), &name)?;
        let signature_path = PathBuf::from(format!("{}.sig", path.display()));
        let exists = |path: &Path| std::fs::symlink_metadata(path).is_ok();
        for path in [&path, &signature_path] {
            if !replace_existing && exists(path) {
                return Err(CliError::DownloadTargetFileAlreadyExists(path.clone()).into());
            }
        }
        if signature.is_none() && exists(&signature_path) {
            return Err(ExitError::new(
                ExitKind::Usage,
                format!(
                    "{} is from a different SBOM. This SBOM has no signature. Delete the file and re-run the command.",
                    signature_path.display()
                ),
            ));
        }
        let mut files = vec![(path.as_path(), &file.bytes[..])];
        if let Some((signature, _)) = &signature {
            files.push((&signature_path, &signature.bytes));
        }
        write_files_all_or_none(&files, replace_existing)?;
        self.out.ok(&serde_json::json!({
            "path": path,
            "bytes": file.bytes.len(),
            "signature_path": signature.as_ref().map(|_| &signature_path),
            "public_key": signature.as_ref().map(|(_, key)| key),
        }));
        self.out.human(format!(
            "Saved {} ({})",
            path.display(),
            human_size(i64::try_from(file.bytes.len()).unwrap_or(i64::MAX))
        ));
        if let Some((_, key)) = signature {
            self.out.human(format!(
                "Check the file with `gradient sbom verify {} {} --key {key}`.",
                path.display(),
                signature_path.display()
            ));
        }
        Ok(())
    }
}

fn finished_evaluation_id_or_reason(
    id: EvaluationId,
    commit: &str,
    status: EvaluationStatus,
) -> Result<EvaluationId, ExitError> {
    if eval_is_terminal(status) {
        Ok(id)
    } else {
        Err(ExitError::exit_release_not_ready(format!(
            "Evaluation {id} for commit {commit} hasn't finished yet: {status}."
        )))
    }
}

fn tag_name(tag: &str) -> &str {
    tag.strip_prefix("refs/tags/").unwrap_or(tag)
}

fn find_release_by_version_or_tag<'a>(
    releases: &'a [ReleaseSummary],
    version_or_tag: &str,
    tag_patterns: &[String],
) -> Option<&'a ReleaseSummary> {
    let tag_version = version_from_tag(version_or_tag, tag_patterns);
    let with_version = |version: &str| {
        releases
            .iter()
            .find(|release| release.version.as_deref() == Some(version))
    };
    with_version(version_or_tag)
        .or_else(|| {
            releases.iter().find(|release| {
                release.git_tag_name.as_deref().map(tag_name) == Some(tag_name(version_or_tag))
            })
        })
        .or_else(|| with_version(&tag_version))
}

fn resolve_commit_hash(commit: Option<String>) -> Result<String, ExitError> {
    if let Some(commit) = &commit
        && commit.len() == FULL_COMMIT_HASH_LENGTH
        && commit.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Ok(commit.to_ascii_lowercase());
    }
    let unreadable = |error: git2::Error| {
        ExitError::new(
            ExitKind::Usage,
            format!(
                "Can't read the Git checkout in the current directory: {}. Pass the full commit hash with `--commit`.",
                error.message()
            ),
        )
    };
    let repository = match Repository::discover(".") {
        Ok(repository) => repository,
        Err(error) if error.code() == ErrorCode::NotFound => {
            return Err(commit_not_found(commit.as_deref()));
        }
        Err(error) => return Err(unreadable(error)),
    };
    let resolved = repository
        .revparse_single(commit.as_deref().unwrap_or("HEAD"))
        .and_then(|object| object.peel_to_commit());
    match (resolved, commit) {
        (Ok(found), _) => Ok(found.id().to_string()),
        (Err(error), Some(commit))
            if matches!(
                error.code(),
                ErrorCode::NotFound | ErrorCode::InvalidSpec | ErrorCode::Peel
            ) =>
        {
            Err(commit_not_found(Some(&commit)))
        }
        (Err(error), _) => Err(unreadable(error)),
    }
}

fn commit_not_found(commit: Option<&str>) -> ExitError {
    ExitError::new(
        ExitKind::Usage,
        match commit {
            Some(commit) => format!(
                "'{commit}' is not a commit of the Git checkout in the current directory. Pass the full hash with 40 characters."
            ),
            None => "No Git checkout found in the current directory. Pass the full commit hash with `--commit`.".to_owned(),
        },
    )
}

fn release_ready_with_unknown_packages(state: &ReleaseState) -> bool {
    matches!(
        state,
        ReleaseState::Ready {
            all_packages_known: false,
            ..
        }
    )
}

fn unknown_packages_note(questions: &[OpenQuestion]) -> &'static str {
    if questions.is_empty() {
        "The SBOM is incomplete because at least one store path of this release has no known package."
    } else {
        "The SBOM is incomplete. Some packages in this release still have no known entry."
    }
}

fn format_release_state(state: &ReleaseState) -> String {
    match state {
        ReleaseState::NoFinishedBuild => "no finished build yet".to_owned(),
        ReleaseState::BuildRemoved => {
            "Cleanup deleted the build. Re-evaluate the commit to get a new build.".to_owned()
        }
        ReleaseState::Waiting { no_worker: true } => {
            "Waiting for a worker that can read packages, but no such worker has connected"
                .to_owned()
        }
        ReleaseState::Waiting { no_worker: false } => {
            "waiting for the start of the reading".to_owned()
        }
        ReleaseState::Reading { done, total } => format!("{done} of {total} packages read"),
        ReleaseState::Failed { message, .. } => {
            format!("reading the packages failed: {message}")
        }
        ReleaseState::Ready {
            open_questions,
            open_questions_can_change,
            has_unread_lock_files,
            all_packages_known,
        } => {
            let none_open = *open_questions == 0;
            let incomplete = none_open && !has_unread_lock_files && !all_packages_known;
            let not_final = *open_questions_can_change && (!none_open || *has_unread_lock_files);
            let count = match open_questions {
                0 => "no open questions".to_owned(),
                1 => "1 open question".to_owned(),
                many => format!("{many} open questions"),
            };
            let before = if incomplete { "incomplete, " } else { "" };
            let after = if not_final { " so far" } else { "" };
            format!("{before}{count}{after}")
        }
    }
}

fn format_open_question(question: &OpenQuestion, packages: &[PackageRow], product: &str) -> String {
    let mut ids = vec![question.package.as_str()];
    let others = question.other_package_ids.iter().map(String::as_str);
    ids.extend(others.filter(|id| *id != question.package));
    let names = ids
        .into_iter()
        .map(|id| match packages.iter().find(|row| row.id == id) {
            Some(row) => package_display_name(&row.name, row.version.as_deref()),
            None if id == "product" => product.to_owned(),
            None => id.to_owned(),
        });
    let names = join_names_with_more(names.collect());
    let file = question
        .file
        .as_ref()
        .map(|file| format!(" ({file})"))
        .unwrap_or_default();
    let missing = missing_text(&question.kind);
    let suggested = format_suggested_answers(&question.suggestions);
    format!("{names}: {missing}{file}{suggested}")
}

fn package_display_name(name: &str, version: Option<&str>) -> String {
    match version {
        Some(version) => format!("{name} {version}"),
        None => name.to_owned(),
    }
}

fn join_names_with_more(names: Vec<String>) -> String {
    match names.len().checked_sub(MAX_PRINTED_NAMES) {
        None | Some(0) => names.join(", "),
        Some(more) => format!("{} and {more} more", names[..MAX_PRINTED_NAMES].join(", ")),
    }
}

fn format_suggested_answers(suggestions: &[SuggestedAnswer]) -> String {
    if suggestions.is_empty() {
        return String::new();
    }
    let answers = suggestions.iter().map(|suggestion| {
        let value = format_answer_value(&suggestion.value);
        format!("{value} ({})", suggestion.found_in)
    });
    format!(
        "\n    suggested: {}",
        answers.collect::<Vec<_>>().join(", ")
    )
}

fn format_answer_value(value: &str) -> String {
    let package_names = |packages: &[Value]| {
        let names = packages.iter().filter_map(|package| {
            Some(package_display_name(
                package["name"].as_str()?,
                package["version"].as_str(),
            ))
        });
        join_names_with_more(names.collect())
    };
    match value {
        "null" => return "no version".to_owned(),
        "no_other_packages"
        | "lists_no_packages"
        | "use_lock_file"
        | "unread_lines_are_no_packages"
        | "uploaded_sbom" => return value.replace('_', " "),
        _ => {}
    }
    let Ok(answer) = serde_json::from_str::<Value>(value) else {
        return value.to_owned();
    };
    if let Some(libraries) = answer["libraries"].as_array() {
        let names = libraries.iter().filter_map(Value::as_str);
        return match libraries.is_empty() {
            true => "none of these libraries".to_owned(),
            false => join_names_with_more(names.map(str::to_owned).collect()),
        };
    }
    if let Some(packages) = answer["packages"].as_array().or(answer.as_array()) {
        return package_names(packages);
    }
    match (answer["package"].as_str(), answer["name"].as_str()) {
        (Some(package), _) => format!("the packages of {package}"),
        (_, Some(name)) => name.to_owned(),
        _ => value.to_owned(),
    }
}

fn missing_text(kind: &OpenQuestionKind) -> String {
    let text = match kind {
        OpenQuestionKind::Manufacturer => "manufacturer missing",
        OpenQuestionKind::MissingLicense => "license missing",
        OpenQuestionKind::MissingCreator => "creator missing",
        OpenQuestionKind::UnknownLockFile => "unknown format of the lock file",
        OpenQuestionKind::FailedLockFile { error } => {
            return format!("lock file not readable: {error}");
        }
        OpenQuestionKind::LockFileTooLarge => "lock file too large to read",
        OpenQuestionKind::SubfolderLockFileListsProgram => {
            "another lock file may list packages for this program"
        }
        OpenQuestionKind::ProgramWithoutPackageList => {
            "program without a list of the packages inside it"
        }
        OpenQuestionKind::RemainingSourceFolderFiles {
            lock_files,
            programs,
            ..
        } => {
            return format!(
                "source folder with files that may contain additional packages ({lock_files} lock files, {programs} programs)"
            );
        }
        OpenQuestionKind::StaticLibrariesLinked {
            libraries,
            unreadable_libraries,
        } => {
            let names = libraries.iter().map(|library| {
                if unreadable_libraries.contains(library) {
                    format!("{library} (could not be read)")
                } else {
                    library.clone()
                }
            });
            return format!(
                "static libraries that the build had available: {}",
                names.collect::<Vec<_>>().join(", ")
            );
        }
        OpenQuestionKind::SourceUnavailable => "source code not available",
        OpenQuestionKind::ChecksumUnavailable => "checksum not available",
        OpenQuestionKind::RequiredSoftwareNotDelivered => {
            "needs software that the product does not contain"
        }
        OpenQuestionKind::MissingVersion => "version missing",
        OpenQuestionKind::CorrectedSourceDiffers => {
            "a user corrected the packages for a different source"
        }
        OpenQuestionKind::AddedPackagesNeedReview => {
            "packages added by a user need a review for this version"
        }
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test(start_paused = true)]
    async fn an_unknown_host_ends_the_wait_only_before_the_first_answer() {
        use RetryPossibility::{CanSucceed, CanSucceedIfHostKnown, CannotSucceed};

        for (failures, attempts, succeeds) in [
            (&[(CanSucceedIfHostKnown, false)][..], 1, false),
            (&[(CanSucceedIfHostKnown, true)], 2, true),
            (
                &[(CanSucceed, false), (CanSucceedIfHostKnown, false)],
                2,
                false,
            ),
            (
                &[
                    (CanSucceed, true),
                    (CanSucceed, false),
                    (CanSucceedIfHostKnown, false),
                ],
                4,
                true,
            ),
            (&[(CanSucceed, true), (CannotSucceed, true)], 2, false),
        ] {
            let wait = WaitArgs {
                wait: true,
                timeout: 3600,
            };
            let done = Cell::new(0);
            let answered = Cell::new(false);
            let result = wait_for_final_status(&wait, &answered, Output::new(true), async || {
                let at = done.replace(done.get() + 1);
                failures.get(at).map_or(Ok(()), |&(retry, answers)| {
                    answered.set(answered.get() || answers);
                    Err(ExitError {
                        retry,
                        ..ExitError::new(ExitKind::Api, "x")
                    })
                })
            })
            .await;
            assert_eq!(result.is_ok(), succeeds, "{failures:?}");
            assert_eq!(done.get(), attempts, "{failures:?}");
        }
    }

    #[tokio::test]
    async fn the_first_answer_of_a_try_makes_the_host_known() {
        let no_products = serde_json::json!({
            "error": false,
            "message": {
                "products": [],
                "building_tags": []
            }
        });
        for (answer, known) in [
            (
                Some(ResponseTemplate::new(200).set_body_json(no_products)),
                true,
            ),
            (Some(ResponseTemplate::new(503)), true),
            (None, false),
        ] {
            let server = MockServer::start().await;
            let mut url = server.uri();
            match answer {
                Some(answer) => Mock::given(any()).respond_with(answer).mount(&server).await,
                None => url = "http://127.0.0.1:1".to_owned(),
            }
            let target = NamedTarget {
                client: Client::builder()
                    .base_url(url)
                    .token("token")
                    .build()
                    .expect("a client"),
                project: "acme".to_owned(),
                task: "web".to_owned(),
                product: "gateway".to_owned(),
                version: "2.5.0".to_owned(),
                out: Output::new(true),
                server_answered: Cell::new(false),
            };
            let error = target.find_release().await.err().expect("an error");
            assert_eq!(target.server_answered.get(), known, "{}", error.message);
        }
    }
}
