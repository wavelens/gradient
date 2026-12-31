/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::download::human_size;
use crate::config::*;
use crate::input::{client_from_config, confirm_change};
use crate::output::{ExitKind, Output};
use clap::Subcommand;
use connector::api::CreatePullRequestRequest;
use connector::pull_requests::{SecretMaskerAddress, redact_through_agent};
use git2::{Delta, Diff, DiffFormat, DiffOptions, Oid, Repository};
use std::path::{Path, PathBuf};

const AGENT: &str = "http://127.0.0.1:7777";
const JOB_TOKEN_PREFIX: &str = "GRJ_";

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Open or update a pull request with the working tree changes of the selected task
    Open {
        /// Pull request title
        #[arg(long)]
        title: String,
        /// File holding the pull request body
        #[arg(long)]
        body: Option<PathBuf>,
        /// Branch to push (default: derived from the touched paths)
        #[arg(long)]
        branch: Option<String>,
        /// Branch the pull request targets (default: the repository's default branch)
        #[arg(long)]
        base: Option<String>,
        /// Paths to include, untracked files too (default: every change)
        paths: Vec<String>,
        /// Upload these changes without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Call this command from an exec job. Set the pull request comment for that job and replace the previous text.
    SetComment {
        /// Markdown text of the comment (default: read from standard input)
        text: Option<String>,
    },
}

pub async fn handle(cmd: Commands, out: Output) {
    match cmd {
        Commands::Open {
            title,
            body,
            branch,
            base,
            paths,
            yes,
        } => {
            let request = OpenRequest {
                title,
                body,
                branch,
                base,
                paths,
                yes,
            };
            open(request, out).await
        }
        Commands::SetComment { text } => set_comment(text, out).await,
    }
}

struct OpenRequest {
    title: String,
    body: Option<PathBuf>,
    branch: Option<String>,
    base: Option<String>,
    paths: Vec<String>,
    yes: bool,
}

async fn open(request: OpenRequest, out: Output) {
    let (project, task) = selected_task(out);
    let in_job = is_gradient_ci_job();
    let repo = Repository::discover(".")
        .unwrap_or_else(|e| out.err(ExitKind::Usage, format!("no git repository here: {e}")));
    let env_commit = std::env::var("GRADIENT_COMMIT").ok();
    let start = start_commit(&repo, env_commit.as_deref(), request.base.as_deref())
        .unwrap_or_else(|e| out.err(ExitKind::Usage, e));
    let patch = working_tree_patch(&repo, start, &request.paths)
        .unwrap_or_else(|e| out.err(ExitKind::Api, format!("diff the working tree: {e}")));
    if patch.diff.is_empty() {
        out.err(ExitKind::Api, "Nothing to open a pull request for.");
    }

    let mut body = CreatePullRequestRequest {
        title: request.title,
        body: request.body.map(|file| read_body(&file, out)),
        branch: request.branch,
        base: request.base,
        patch: String::from_utf8_lossy(&patch.diff).into_owned(),
        commit: (!in_job).then(|| start.to_string()),
    };
    if in_job {
        for text in [&mut body.title, &mut body.patch]
            .into_iter()
            .chain(body.body.as_mut())
            .chain(body.branch.as_mut())
        {
            *text = mask_secrets(text, out).await;
        }
    } else {
        out.progress("The pull request includes these files.");
        for file in &patch.files {
            out.progress(file);
        }
        if !confirm_change(
            &format!("Upload them to a pull request of task '{project}/{task}'?"),
            request.yes,
            out,
        ) {
            return;
        }
    }
    match client_from_config(out)
        .pull_requests()
        .open(&project, &task, body)
        .await
    {
        Ok(opened) => {
            out.ok(&opened);
            out.human(&opened.url);
        }
        Err(e) => out.fail(e),
    }
}

async fn set_comment(text: Option<String>, out: Output) {
    let job = std::env::var("GRADIENT_JOB")
        .unwrap_or_else(|_| out.err(ExitKind::Usage, "Run this command inside an exec job."));
    let text = text.unwrap_or_else(|| {
        std::io::read_to_string(std::io::stdin()).unwrap_or_else(|e| {
            out.err(
                ExitKind::Usage,
                format!("read the comment text from standard input: {e}"),
            )
        })
    });
    let text = mask_secrets(&text, out).await;
    match client_from_config(out)
        .exec_jobs()
        .set_comment(&job, text)
        .await
    {
        Ok(saved) => {
            out.ok(&saved);
            out.human("Comment saved.");
        }
        Err(e) => out.fail(e),
    }
}

fn is_gradient_ci_job() -> bool {
    std::env::var_os("GRADIENT_JOB").is_some()
        || saved_login_for_invocation()
            .token()
            .is_some_and(|token| token.starts_with(JOB_TOKEN_PREFIX))
}

async fn mask_secrets(text: &str, out: Output) -> String {
    let address = match std::env::var_os("GRADIENT_AGENT_HTTP_SOCKET") {
        Some(socket) => SecretMaskerAddress::UnixSocket(socket.into()),
        None => SecretMaskerAddress::HttpUrl(AGENT.to_owned()),
    };
    let masked = redact_through_agent(&address, text.as_bytes().to_vec())
        .await
        .unwrap_or_else(|e| out.err(ExitKind::Api, format!("mask secret values: {e}")));
    String::from_utf8_lossy(&masked).into_owned()
}

fn selected_task(out: Output) -> (String, String) {
    selected_task_ids().unwrap_or_else(|| {
        out.err(
            ExitKind::Usage,
            "Select a task with 'gradient task select <name>' or run inside an exec job.",
        )
    })
}

fn read_body(file: &PathBuf, out: Output) -> String {
    std::fs::read_to_string(file).unwrap_or_else(|e| {
        out.err(
            ExitKind::Usage,
            format!("read the body file {}: {e}", file.display()),
        )
    })
}

pub(crate) fn start_commit(
    repo: &Repository,
    env_commit: Option<&str>,
    base: Option<&str>,
) -> Result<Oid, String> {
    if let Some(commit) = env_commit {
        return Oid::from_str(commit).map_err(|e| format!("GRADIENT_COMMIT {commit}: {e}"));
    }
    merge_base_with_origin(repo, base).map_err(|e| {
        format!(
            "no start commit ({}): set GRADIENT_COMMIT or pass --base naming a branch of the origin remote",
            e.message()
        )
    })
}

fn merge_base_with_origin(repo: &Repository, base: Option<&str>) -> Result<Oid, git2::Error> {
    let head = repo.head()?.peel_to_commit()?.id();
    let remote_ref = format!("refs/remotes/origin/{}", base.unwrap_or("HEAD"));
    let remote = repo
        .find_reference(&remote_ref)?
        .resolve()?
        .peel_to_commit()?
        .id();
    repo.merge_base(head, remote)
}

pub(crate) struct WorkingTreePatch {
    diff: Vec<u8>,
    files: Vec<DiffFile>,
}

#[derive(Debug, PartialEq, Eq)]
struct DiffFile {
    path: PathBuf,
    status: &'static str,
    size: u64,
}

impl std::fmt::Display for DiffFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size = human_size(i64::try_from(self.size).unwrap_or(i64::MAX));
        write!(f, "  {:<8} {} ({size})", self.status, self.path.display())
    }
}

fn files_of_diff(repo: &Repository, diff: &Diff<'_>) -> Vec<DiffFile> {
    let root = repo.workdir().unwrap_or(Path::new("."));
    diff.deltas()
        .filter_map(|delta| {
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())?;
            Some(DiffFile {
                path: path.to_owned(),
                status: match delta.status() {
                    Delta::Untracked | Delta::Added => "new",
                    Delta::Deleted => "deleted",
                    _ => "changed",
                },
                size: std::fs::symlink_metadata(root.join(path)).map_or(0, |file| file.len()),
            })
        })
        .collect()
}

pub(crate) fn working_tree_patch(
    repo: &Repository,
    start: Oid,
    paths: &[String],
) -> Result<WorkingTreePatch, git2::Error> {
    let start_tree = repo.find_commit(start)?.tree()?;
    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .show_binary(true);
    for path in paths {
        options.pathspec(path);
    }
    let diff = repo.diff_tree_to_workdir_with_index(Some(&start_tree), Some(&mut options))?;
    let mut patch = Vec::new();
    diff.print(DiffFormat::Patch, |_, _, line| {
        if matches!(line.origin(), '+' | '-' | ' ') {
            patch.push(line.origin() as u8);
        }
        patch.extend_from_slice(line.content());
        true
    })?;
    Ok(WorkingTreePatch {
        diff: patch,
        files: files_of_diff(repo, &diff),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::Signature;
    use tempfile::TempDir;

    fn repo_with(files: &[(&str, &str)]) -> (TempDir, Repository, Oid) {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        for (path, contents) in files {
            std::fs::write(dir.path().join(path), contents).unwrap();
        }
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = Signature::now("t", "t@example.com").unwrap();
        let start = repo
            .commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        drop(tree);
        (dir, repo, start)
    }

    #[test]
    fn pr_open_includes_untracked_listed_paths() {
        let (dir, repo, start) = repo_with(&[("flake.lock", "a"), ("README", "r")]);
        std::fs::write(dir.path().join("flake.lock"), "b").unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "new").unwrap();
        std::fs::write(dir.path().join("README"), "changed").unwrap();

        let patch =
            working_tree_patch(&repo, start, &["flake.lock".into(), "Cargo.lock".into()]).unwrap();
        let diff = String::from_utf8(patch.diff).unwrap();

        assert!(diff.contains("+++ b/flake.lock") && diff.contains("+++ b/Cargo.lock"));
        assert!(!diff.contains("README"));
        assert_eq!(
            patch
                .files
                .iter()
                .map(DiffFile::to_string)
                .collect::<Vec<_>>(),
            ["  new      Cargo.lock (3 B)", "  changed  flake.lock (1 B)"]
        );
    }

    #[test]
    fn the_start_commit_comes_from_the_job_context_first() {
        let (_dir, repo, start) = repo_with(&[("a", "1")]);

        assert_eq!(
            start_commit(&repo, Some(&start.to_string()), None).unwrap(),
            start
        );
        assert!(
            start_commit(&repo, None, None)
                .unwrap_err()
                .contains("GRADIENT_COMMIT")
        );
    }
}
