/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use git2::{DiffOptions, Patch, Repository};
use gradient_redact::SecretRedactor;
use gradient_wire::types::TREE_PATCH_OUTPUT;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::exec_agent_location::ExecAgentLocation;
use crate::http::HttpState;
use crate::run::{as_program_user, note};

const MAX_PATCH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LEFT_OUT_FILES_SHOWN: usize = 20;
const PATCH_WRITE_TIMEOUT: Duration = Duration::from_secs(300);

pub fn write_patch_and_left_out_files(work: &Path, start_commit: &str) -> Result<()> {
    let mut patch = std::io::stdout().lock();
    let left_out = tree_patch(work, start_commit, MAX_PATCH_BYTES, &mut patch)?;
    patch.flush()?;
    for (path, size) in left_out.iter().take(MAX_LEFT_OUT_FILES_SHOWN) {
        eprintln!(
            "left out of the patch, too large: {} ({size} bytes)",
            path.display()
        );
    }
    if left_out.len() > MAX_LEFT_OUT_FILES_SHOWN {
        eprintln!(
            "left out of the patch: {} more files",
            left_out.len() - MAX_LEFT_OUT_FILES_SHOWN
        );
    }
    Ok(())
}

fn tree_patch(
    work: &Path,
    start_commit: &str,
    max_bytes: u64,
    patch: &mut impl Write,
) -> Result<Vec<(PathBuf, u64)>> {
    let repo = Repository::open(work)?;
    repo.set_workdir(work, false)?;
    let start = repo.revparse_single(start_commit)?.peel_to_tree()?;
    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .show_binary(true);
    let diff = repo.diff_tree_to_workdir_with_index(Some(&start), Some(&mut options))?;

    let mut left = max_bytes;
    let mut left_out = Vec::new();
    for (index, delta) in diff.deltas().enumerate() {
        let file = delta.new_file();
        let mut file_patch = Vec::new();
        if file.size() <= left
            && let Some(mut changes) = Patch::from_diff(&diff, index)?
        {
            changes.print(&mut |_, _, line| {
                if matches!(line.origin(), '+' | '-' | ' ') {
                    file_patch.push(line.origin() as u8);
                }
                file_patch.extend_from_slice(line.content());
                true
            })?;
        }
        if file.size() > left || file_patch.len() as u64 > left {
            let path = file.path().unwrap_or(Path::new("")).to_owned();
            left_out.push((path, file.size()));
            continue;
        }
        left -= file_patch.len() as u64;
        patch.write_all(&file_patch)?;
    }
    Ok(left_out)
}

pub async fn upload_tree_patch(
    work: &Path,
    start_commit: &str,
    redactor: &SecretRedactor,
    http: &HttpState,
) {
    let child = mask_patch_from_child(work, start_commit, redactor);
    let written = match tokio::time::timeout(PATCH_WRITE_TIMEOUT, child).await {
        Ok(written) => written,
        Err(_) => Err(anyhow::anyhow!(
            "the patch was not finished within {} s",
            PATCH_WRITE_TIMEOUT.as_secs()
        )),
    };
    let (patch, messages) = match written {
        Ok(written) => written,
        Err(reason) => {
            note(
                &http.output,
                &format!("cannot diff the tree for {TREE_PATCH_OUTPUT}: {reason:#}"),
            )
            .await;
            return;
        }
    };
    if !messages.is_empty() {
        note(&http.output, messages.trim_end()).await;
    }
    if patch.is_empty() {
        return;
    }
    if let Err(failure) = http
        .uploads
        .upload_bytes(&http.link, TREE_PATCH_OUTPUT, patch)
        .await
    {
        note(
            &http.output,
            &format!("cannot upload {TREE_PATCH_OUTPUT}: {failure}"),
        )
        .await;
    }
}

async fn mask_patch_from_child(
    work: &Path,
    start_commit: &str,
    redactor: &SecretRedactor,
) -> Result<(Bytes, String)> {
    let agent = std::env::current_exe().context("find the program file of the guest agent")?;
    let agent = agent
        .to_str()
        .context("find the program file of the guest agent")?;
    let mut child = as_program_user(agent, &[], false, ExecAgentLocation::current())
        .arg("tree-patch")
        .arg(work)
        .arg(start_commit)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (patch, messages, status) = tokio::try_join!(
        masked(child.stdout.take(), redactor),
        masked(child.stderr.take(), redactor),
        child.wait()
    )?;
    let messages = String::from_utf8_lossy(&messages).into_owned();
    if !status.success() {
        bail!("{}", messages.trim_end());
    }
    Ok((patch.into(), messages))
}

async fn masked(
    source: Option<impl AsyncRead + Unpin>,
    redactor: &SecretRedactor,
) -> std::io::Result<Vec<u8>> {
    let Some(source) = source else {
        return Ok(Vec::new());
    };
    let mut source = source.take(MAX_PATCH_BYTES);
    let mut redactor = redactor.stream();
    let mut masked = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        match source.read(&mut chunk).await? {
            0 => break,
            read => masked.extend(redactor.push(&chunk[..read])),
        }
    }
    masked.extend(redactor.finish());
    Ok(masked)
}

#[cfg(test)]
mod tests {
    use git2::{ApplyLocation, Diff, Signature};

    use super::*;

    fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Repository, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        for (name, content) in files {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let commit = {
            let mut index = repo.index().unwrap();
            for (name, _) in files {
                index.add_path(Path::new(name)).unwrap();
            }
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let signature = Signature::now("gradient", "gradient@example.com").unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "start", &tree, &[])
                .unwrap()
        };
        (dir, repo, commit.to_string())
    }

    fn start_files() -> [(&'static str, &'static str); 2] {
        [("flake.lock", "lock-a\n"), ("README", "readme\n")]
    }

    fn patch_of(work: &Path, start: &str) -> Vec<u8> {
        let mut patch = Vec::new();
        let left_out = tree_patch(work, start, MAX_PATCH_BYTES, &mut patch).unwrap();
        assert!(left_out.is_empty());
        patch
    }

    #[test]
    fn an_unchanged_tree_has_no_patch() {
        let (dir, _repo, start) = repo_with(&start_files());

        assert!(patch_of(dir.path(), &start).is_empty());
    }

    #[test]
    fn a_new_untracked_file_is_in_the_tree_patch() {
        let (dir, _repo, start) = repo_with(&start_files());
        std::fs::write(dir.path().join("new.lock"), "new\n").unwrap();

        let patch = String::from_utf8(patch_of(dir.path(), &start)).unwrap();

        assert!(patch.contains("+++ b/new.lock"), "{patch}");
    }

    #[test]
    fn text_and_binary_changes_apply_back_on_the_start_commit() {
        let (dir, _repo, start) = repo_with(&start_files());
        std::fs::write(dir.path().join("flake.lock"), "lock-b\n").unwrap();
        std::fs::write(dir.path().join("logo"), b"\x89PNG\0\x01\x02").unwrap();
        let patch = patch_of(dir.path(), &start);
        let (fresh, fresh_repo, _) = repo_with(&start_files());

        fresh_repo
            .apply(
                &Diff::from_buffer(&patch).unwrap(),
                ApplyLocation::WorkDir,
                None,
            )
            .unwrap();

        let read = |name: &str| std::fs::read(fresh.path().join(name)).unwrap();
        assert_eq!(read("flake.lock"), b"lock-b\n");
        assert_eq!(read("logo"), b"\x89PNG\0\x01\x02");
    }

    #[test]
    fn a_file_above_the_limit_is_left_out_and_smaller_files_stay() {
        let (dir, _repo, start) = repo_with(&start_files());
        std::fs::write(dir.path().join("dataset"), "x".repeat(4096)).unwrap();
        std::fs::write(dir.path().join("flake.lock"), "lock-b\n").unwrap();

        let mut patch = Vec::new();
        let left_out = tree_patch(dir.path(), &start, 1024, &mut patch).unwrap();

        assert_eq!(left_out, [(PathBuf::from("dataset"), 4096)]);
        let patch = String::from_utf8(patch).unwrap();
        assert!(patch.contains("+lock-b"), "{patch}");
        assert!(!patch.contains("dataset"), "{patch}");
    }

    #[test]
    fn a_work_tree_set_by_the_program_does_not_change_the_compared_directory() {
        let (dir, repo, start) = repo_with(&start_files());
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("private"), "private\n").unwrap();
        repo.config()
            .unwrap()
            .set_str("core.worktree", other.path().to_str().unwrap())
            .unwrap();

        assert!(patch_of(dir.path(), &start).is_empty());
    }
}
