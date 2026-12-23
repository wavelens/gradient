/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod apply;
pub mod branch;

use crate::actions::send::open_pr::configured_commit_ident;
use crate::context::CiContext;
use crate::task_commit_status_posting::build_task_git_host_client;
use anyhow::{Context, anyhow};
use git2::{Repository, Tree};
use gradient_db::git_host_connection_repository_grants::GitHostConnectionRepositoryGrantError;
use gradient_db::lookup::by_id;
use gradient_git_host::reporter::{CiReporter, parse_owner_repo};
use gradient_git_host::{BranchCommit, CommitFile, CommitIdent};
use gradient_types::input::{InputError, redact_credentials, vec_to_hex};
use gradient_types::{
    ECommit, EEvaluation, EExecJob, EProject, ExecJobId, GitHostConnectionId, MCommit, MTask,
    RepositoryUrl,
};
use sea_orm::{ConnectionTrait, DbErr};

pub use apply::{merge_changed_files_into_base, patch_paths, patched_files};
pub use branch::{JOB_BRANCH_PREFIX, default_branch_name};
pub use gradient_wire::types::MAX_PULL_REQUEST_PATCH_BYTES;

pub const MAX_PULL_REQUEST_PATCH_FILE_COUNT: usize = 1000;
pub const MAX_PULL_REQUEST_PATCH_FILE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PULL_REQUEST_PATCH_WRITTEN_FILES_TOTAL_BYTES: usize = 32 * 1024 * 1024;

const COMMIT_HASH_BYTES: usize = 20;

#[derive(Debug, Clone)]
pub struct PatchPullRequest {
    pub task: MTask,
    pub start_commit: String,
    pub patch: Vec<u8>,
    pub title: String,
    pub body: String,
    pub branch: String,
    pub base: Option<String>,
    pub job: Option<ExecJobId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedPullRequest {
    pub url: String,
    pub number: i64,
    pub branch: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PullRequestError {
    #[error("The task has no active open_pr action. Add one to allow pull requests.")]
    NoOpenPullRequestAction,
    #[error("The task has no connection to a Git host.")]
    NoGitHostConnection,
    #[error("the job's evaluation has no git commit to apply the patch to")]
    NoCommit,
    #[error("the patch deletes {0}; deleting files is not supported")]
    DeletesFile(String),
    #[error("the patch does not apply: {0}")]
    DoesNotApply(String),
    #[error("{0} is not a relative path inside the repository")]
    PathIsNotRelativeInsideRepository(String),
    #[error(
        "the patch ran and git stored file mode {mode:o} for {path}. that mode is not a regular file (symlink 120000, submodule 160000, missing 0)"
    )]
    PathIsNotRegularFile { path: String, mode: u32 },
    #[error("too many files in patch: {count}, allowed {limit}")]
    PatchExceedsMaximumFileCount { count: usize, limit: usize },
    #[error("{path} is over the {limit} byte limit")]
    PatchExceedsSizeLimit { path: String, limit: usize },
    #[error("the patch changes nothing")]
    Empty,
    #[error(
        "the patch and newer commits on the base branch change the same lines of: {0}. Start again from the newest commit."
    )]
    ConflictsWithBase(String),
    #[error("the repository URL of the task does not match an allowed URL: {0}")]
    InvalidRepositoryUrl(InputError),
    #[error("{0}")]
    GitHostConnectionCannotActOnTaskRepository(GitHostConnectionRepositoryGrantError),
    #[error(
        "`{0}` is the base branch or the default branch of the repository. Choose another branch for the pull request."
    )]
    HeadBranchIsBaseOrDefault(String),
    #[error("the Git host refused the pull request: {0:#}")]
    Forge(anyhow::Error),
}

pub async fn open_from_patch(
    ctx: &CiContext,
    mut request: PatchPullRequest,
) -> Result<OpenedPullRequest, PullRequestError> {
    let repository: RepositoryUrl = request
        .task
        .repository
        .parse()
        .map_err(PullRequestError::InvalidRepositoryUrl)?;
    let (owner, repo) = parse_owner_repo(&request.task.repository).ok_or_else(|| {
        PullRequestError::Forge(anyhow!(
            "cannot read owner and repository from {}",
            redact_credentials(&request.task.repository)
        ))
    })?;
    let connection = request
        .task
        .git_host_connection
        .ok_or(PullRequestError::NoGitHostConnection)?;
    let reporter = build_task_git_host_client(ctx, &request.task)
        .await
        .map_err(PullRequestError::Forge)?
        .map_err(PullRequestError::GitHostConnectionCannotActOnTaskRepository)?;
    let base = match request.base.take() {
        Some(base) => base,
        None => reporter
            .default_branch(&owner, &repo)
            .await
            .map_err(PullRequestError::Forge)?,
    };
    let patch = std::mem::take(&mut request.patch);
    let (parent_commit, files) = update_patch_on_latest_base(
        ctx,
        &request.task,
        repository,
        &request.start_commit,
        &base,
        move |repository, start| patched_files(repository, start, &patch),
    )
    .await?;
    request.base = Some(base);
    let author = configured_commit_ident(
        &ctx.db.config.pull_requests.commit_name,
        &ctx.db.config.pull_requests.commit_email,
    );
    let opened = open_with_reporter(
        reporter.as_ref(),
        &owner,
        &repo,
        files,
        &parent_commit,
        &request,
        author,
    )
    .await?;
    record_for_job(ctx, &request, connection, &opened).await?;
    Ok(opened)
}

pub(crate) async fn open_with_reporter(
    reporter: &dyn CiReporter,
    owner: &str,
    repo: &str,
    files: Vec<CommitFile>,
    parent_commit: &str,
    request: &PatchPullRequest,
    author: Option<CommitIdent>,
) -> Result<OpenedPullRequest, PullRequestError> {
    let default_branch = reporter
        .default_branch(owner, repo)
        .await
        .map_err(PullRequestError::Forge)?;
    let base = request.base.as_ref().unwrap_or(&default_branch).clone();
    ensure_head_not_base_or_default(&request.branch, &[&base, &default_branch])?;
    let commit = BranchCommit {
        message: request.title.clone(),
        author,
        files,
        parent_commit: parent_commit.to_owned(),
    };
    reporter
        .upsert_branch(owner, repo, &request.branch, &base, &commit)
        .await
        .map_err(PullRequestError::Forge)?;
    let pr = reporter
        .open_or_update_pr(
            owner,
            repo,
            &request.branch,
            &base,
            &request.title,
            &request.body,
        )
        .await
        .map_err(PullRequestError::Forge)?;
    Ok(OpenedPullRequest {
        url: pr.url.unwrap_or_default(),
        number: pr.number,
        branch: request.branch.clone(),
    })
}

pub(crate) fn ensure_head_not_base_or_default(
    branch: &str,
    base_and_default: &[&str],
) -> Result<(), PullRequestError> {
    if base_and_default.contains(&branch) {
        return Err(PullRequestError::HeadBranchIsBaseOrDefault(
            branch.to_owned(),
        ));
    }
    Ok(())
}

pub async fn evaluation_commit_of_job<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<String, PullRequestError> {
    let commit = evaluation_commit_row(db, job)
        .await
        .context("load the job's evaluation commit")
        .map_err(PullRequestError::Forge)?
        .filter(|commit| commit.hash.len() == COMMIT_HASH_BYTES)
        .ok_or(PullRequestError::NoCommit)?;
    Ok(vec_to_hex(&commit.hash))
}

async fn evaluation_commit_row<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Option<MCommit>, DbErr> {
    let Some(job) = by_id::<EExecJob, _>(db, job).await? else {
        return Ok(None);
    };
    let Some(evaluation) = by_id::<EEvaluation, _>(db, job.evaluation).await? else {
        return Ok(None);
    };
    by_id::<ECommit, _>(db, evaluation.commit).await
}

pub(crate) async fn update_patch_on_latest_base<F>(
    ctx: &CiContext,
    task: &MTask,
    repository: RepositoryUrl,
    start_commit: &str,
    base: &str,
    change: F,
) -> Result<(String, Vec<CommitFile>), PullRequestError>
where
    F: FnOnce(&Repository, &Tree<'_>) -> Result<Vec<CommitFile>, PullRequestError> + Send + 'static,
{
    let latest = gradient_sources::remote_branch_head(&ctx.db, task, Some(base))
        .await
        .with_context(|| format!("read the newest commit of {base}"))
        .map_err(PullRequestError::Forge)?;
    let latest = vec_to_hex(&latest.commit);
    let credentials = load_task_repository_git_credentials(ctx, task, &repository).await?;
    let blocking_credentials = credentials.clone();
    let start_commit = start_commit.to_owned();
    let base_commit = latest.clone();
    let files = tokio::task::spawn_blocking(move || {
        let fetched = gradient_sources::fetch_commit_into_new_bare_temporary_repository(
            &repository,
            &start_commit,
            gradient_sources::SubmoduleFetch::Skip,
            &blocking_credentials,
        )
        .map_err(start_commit_fetch_error_to_does_not_apply)?;
        let start = fetched
            .fetched_commit_tree()
            .map_err(start_commit_fetch_error_to_does_not_apply)?;
        let changed = change(fetched.repository(), &start)?;
        if changed.is_empty() || base_commit == start_commit {
            return Ok(changed);
        }
        let base = fetched
            .fetch_commit_tree(&repository, &base_commit, &blocking_credentials)
            .map_err(PullRequestError::Forge)?;
        merge_changed_files_into_base(fetched.repository(), &start, &base, changed)
    })
    .await;
    gradient_sources::git::save_observed_project_ssh_host_keys(
        &ctx.db.worker_db,
        task.project,
        credentials.ssh_git_private_key_and_known_hosts.as_ref(),
    )
    .await;
    let files = files.map_err(|e| PullRequestError::Forge(anyhow!("apply the patch: {e}")))??;
    if files.is_empty() {
        return Err(PullRequestError::Empty);
    }
    Ok((latest, files))
}

fn start_commit_fetch_error_to_does_not_apply(error: anyhow::Error) -> PullRequestError {
    PullRequestError::DoesNotApply(format!("{error:#}"))
}

async fn load_task_repository_git_credentials(
    ctx: &CiContext,
    task: &MTask,
    repository: &RepositoryUrl,
) -> Result<gradient_sources::GitOperationCredentials, PullRequestError> {
    if !gradient_sources::git::repository_url_may_need_stored_credentials(repository) {
        return Ok(gradient_sources::GitOperationCredentials::default());
    }
    let project = by_id::<EProject, _>(&ctx.db.worker_db, task.project)
        .await
        .context("load the task's project")
        .map_err(PullRequestError::Forge)?
        .ok_or_else(|| PullRequestError::Forge(anyhow!("the task's project is gone")))?;
    gradient_sources::git::load_project_git_credentials_for_repository_url(
        &ctx.db,
        &project,
        Some(task),
        repository,
        None,
    )
    .await
    .map_err(|e| PullRequestError::Forge(anyhow!("read the project's Git credentials: {e}")))
}

async fn record_for_job(
    ctx: &CiContext,
    request: &PatchPullRequest,
    connection: GitHostConnectionId,
    opened: &OpenedPullRequest,
) -> Result<(), PullRequestError> {
    let Some(job) = request.job else {
        return Ok(());
    };
    gradient_db::exec_jobs::pull_requests::record(
        &ctx.db.worker_db,
        job,
        connection,
        &opened.url,
        &opened.branch,
        opened.number,
    )
    .await
    .context("record the job's pull request")
    .map_err(PullRequestError::Forge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use gradient_git_host::PrRef;
    use gradient_git_host::reporter::CiReport;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingReporter {
        branches: Mutex<Vec<String>>,
        opened: Mutex<Vec<String>>,
    }

    impl RecordingReporter {
        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CiReporter for RecordingReporter {
        async fn report(
            &self,
            _report: &CiReport,
        ) -> anyhow::Result<Option<crate::CommitStatusId>> {
            Ok(None)
        }

        async fn upsert_branch(
            &self,
            _owner: &str,
            _repo: &str,
            branch: &str,
            _base: &str,
            _commit: &BranchCommit,
        ) -> anyhow::Result<String> {
            self.branches.lock().unwrap().push(branch.to_owned());
            Ok("0".repeat(40))
        }

        async fn open_or_update_pr(
            &self,
            _owner: &str,
            _repo: &str,
            head: &str,
            _base: &str,
            _title: &str,
            _body: &str,
        ) -> anyhow::Result<PrRef> {
            let mut opened = self.opened.lock().unwrap();
            let number = match opened.iter().position(|branch| branch == head) {
                Some(index) => index,
                None => {
                    opened.push(head.to_owned());
                    opened.len() - 1
                }
            };
            Ok(PrRef {
                number: i64::try_from(number).unwrap() + 1,
                url: Some(format!("https://git.example/pr/{}", number + 1)),
            })
        }

        async fn default_branch(&self, _owner: &str, _repo: &str) -> anyhow::Result<String> {
            Ok("main".into())
        }
    }

    fn files(paths: &[&str]) -> Vec<CommitFile> {
        paths
            .iter()
            .map(|path| CommitFile {
                path: (*path).into(),
                contents: b"x".to_vec(),
                executable: false,
            })
            .collect()
    }

    fn request(paths: &[&str], branch: Option<&str>) -> PatchPullRequest {
        let touched: Vec<String> = paths.iter().map(|path| (*path).into()).collect();
        PatchPullRequest {
            task: MTask::default(),
            start_commit: "0".repeat(40),
            patch: Vec::new(),
            title: "update".into(),
            body: String::new(),
            branch: branch.map_or_else(
                || default_branch_name(Some(ExecJobId::nil()), &touched),
                str::to_owned,
            ),
            base: None,
            job: Some(ExecJobId::nil()),
        }
    }

    #[tokio::test]
    async fn two_patches_with_different_paths_open_two_pull_requests() {
        let reporter = RecordingReporter::default();
        let lock = request(&["flake.lock"], None);
        let cargo = request(&["Cargo.lock"], None);

        let first = open_with_reporter(
            &reporter,
            "acme",
            "infra",
            files(&["flake.lock"]),
            "parent",
            &lock,
            None,
        )
        .await
        .unwrap();
        let second = open_with_reporter(
            &reporter,
            "acme",
            "infra",
            files(&["Cargo.lock"]),
            "parent",
            &cargo,
            None,
        )
        .await
        .unwrap();

        assert_ne!(first.branch, second.branch);
        assert_ne!(first.number, second.number);
        assert_eq!(reporter.opened().len(), 2);
    }

    #[tokio::test]
    async fn a_pull_request_never_writes_to_the_base_or_default_branch() {
        for (branch, base) in [
            ("main", None),
            ("main", Some("release")),
            ("release", Some("release")),
        ] {
            let reporter = RecordingReporter::default();
            let request = PatchPullRequest {
                base: base.map(str::to_owned),
                ..request(&["flake.lock"], Some(branch))
            };

            let refused = open_with_reporter(
                &reporter,
                "acme",
                "infra",
                files(&["flake.lock"]),
                "parent",
                &request,
                None,
            )
            .await;

            assert!(
                matches!(refused, Err(PullRequestError::HeadBranchIsBaseOrDefault(_))),
                "{branch} {base:?}"
            );
            assert!(reporter.branches.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn the_default_branch_follows_the_touched_paths() {
        let job = ExecJobId::nil();
        assert_eq!(
            default_branch_name(Some(job), &["b".into(), "a".into()]),
            default_branch_name(Some(job), &["a".into(), "b".into()])
        );
        assert_ne!(
            default_branch_name(Some(job), &["a".into()]),
            default_branch_name(Some(job), &["b".into()])
        );
        assert!(default_branch_name(Some(job), &["a".into()]).starts_with("gradient/00000000/"));
    }

    #[test]
    fn jobs_created_in_the_same_minute_get_different_default_branches() {
        let paths = ["a".to_owned()];
        assert_ne!(
            default_branch_name(Some(ExecJobId::now_v7()), &paths),
            default_branch_name(Some(ExecJobId::now_v7()), &paths)
        );
    }
}
