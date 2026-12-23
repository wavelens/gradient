/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Gitea, Forgejo and GitLab cannot force-update a ref over their REST API. This push is keeping
//! the PR branch at one clean commit on the current base.

use crate::BranchCommit;
use anyhow::{Context, Result};
use git2::build::TreeUpdateBuilder;
use git2::{FetchOptions, Oid, PushOptions, RemoteCallbacks, Repository, Signature};

pub async fn force_push_lock_commit(
    git_url: String,
    cred_user: String,
    cred_pass: String,
    head: String,
    base: String,
    commit: BranchCommit,
) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let remote_url = git_host_url_with_user_and_password(&git_url, &cred_user, &cred_pass)?;
        commit_and_force_push(&remote_url, &head, &base, &commit)
    })
    .await
    .context("git push task panicked")?
}

fn commit_and_force_push(
    remote_url: &str,
    head: &str,
    base: &str,
    commit: &BranchCommit,
) -> Result<String> {
    let dir = tempfile::tempdir().context("git push tempdir")?;
    let repo = Repository::init_bare(dir.path()).context("init bare repo")?;
    let mut remote = repo
        .remote_anonymous(remote_url)
        .context("anonymous remote")?;
    let parent_id = Oid::from_str(&commit.parent_commit).context("read parent commit hash")?;

    let mut fetch = FetchOptions::new();
    if !remote_url.starts_with('/') {
        fetch.depth(1);
    }
    remote
        .fetch(&[&format!("refs/heads/{base}")], Some(&mut fetch), None)
        .with_context(|| format!("fetch base branch {base}"))?;
    if repo.find_commit(parent_id).is_err() {
        remote
            .fetch(&[&commit.parent_commit], Some(&mut fetch), None)
            .with_context(|| format!("fetch base commit {parent_id}"))?;
    }
    let parent = repo.find_commit(parent_id).context("resolve base commit")?;

    let mut changes = TreeUpdateBuilder::new();
    for file in &commit.files {
        let blob = repo.blob(&file.contents).context("write blob")?;
        changes.upsert(file.path.as_str(), blob, file.file_mode());
    }
    let tree = changes
        .create_updated(&repo, &parent.tree().context("base tree")?)
        .and_then(|tree| repo.find_tree(tree))
        .context("write tree")?;

    let author = commit
        .author
        .as_ref()
        .context("force-push commit requires a resolved author identity")?;
    let sig = Signature::now(&author.name, &author.email).context("commit signature")?;
    let new_commit = repo
        .commit(
            Some(&format!("refs/heads/{head}")),
            &sig,
            &sig,
            &commit.message,
            &tree,
            &[&parent],
        )
        .context("create commit")?;

    let mut callbacks = RemoteCallbacks::new();
    callbacks.push_update_reference(|_, refusal| match refusal {
        Some(reason) => Err(git2::Error::from_str(reason)),
        None => Ok(()),
    });
    let mut push = PushOptions::new();
    push.remote_callbacks(callbacks);
    remote
        .push(
            &[&format!("+refs/heads/{head}:refs/heads/{head}")],
            Some(&mut push),
        )
        .with_context(|| format!("force-push {head}"))?;

    Ok(new_commit.to_string())
}

fn git_host_url_with_user_and_password(
    git_url: &str,
    user: &str,
    password: &str,
) -> Result<String> {
    let mut url = url::Url::parse(git_url).context("Add user and password to Git host URL")?;
    url.set_username(user)
        .and_then(|()| url.set_password(Some(password)))
        .map_err(|()| anyhow::anyhow!("Add user and password to Git host URL"))?;
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitFile, CommitIdent};
    use git2::FileMode;

    fn commit_files(repo: &Repository, files: &[(&str, &str)]) -> Oid {
        let parent = repo
            .find_reference("refs/heads/main")
            .ok()
            .map(|main| main.peel_to_commit().unwrap());
        let mut changes = TreeUpdateBuilder::new();
        for (path, contents) in files {
            changes.upsert(
                *path,
                repo.blob(contents.as_bytes()).unwrap(),
                FileMode::Blob,
            );
        }
        let empty = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let start = parent
            .as_ref()
            .map_or(empty, |commit| commit.tree().unwrap());
        let tree = repo
            .find_tree(changes.create_updated(repo, &start).unwrap())
            .unwrap();
        let signature = Signature::now("t", "t@example.com").unwrap();
        repo.commit(
            Some("refs/heads/main"),
            &signature,
            &signature,
            "change",
            &tree,
            &parent.iter().collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn a_push_writes_one_commit_on_the_given_parent_and_keeps_other_files_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let remote = Repository::init_bare(dir.path()).unwrap();
        let parent = commit_files(&remote, &[("dir/keep.txt", "keep me"), ("run.sh", "old")]);
        commit_files(&remote, &[("later.txt", "pushed after the merge")]);

        let pushed = commit_and_force_push(
            dir.path().to_str().unwrap(),
            "gradient/update",
            "main",
            &BranchCommit {
                message: "update".into(),
                author: Some(CommitIdent {
                    name: "t".into(),
                    email: "t@example.com".into(),
                }),
                files: vec![CommitFile {
                    path: "run.sh".into(),
                    contents: b"new".to_vec(),
                    executable: true,
                }],
                parent_commit: parent.to_string(),
            },
        )
        .unwrap();

        let head = remote
            .find_reference("refs/heads/gradient/update")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(head.id().to_string(), pushed);
        assert_eq!(head.parent_id(0).unwrap(), parent);
        let tree = head.tree().unwrap();
        let script = tree.get_name("run.sh").unwrap();
        assert_eq!(script.filemode(), i32::from(FileMode::BlobExecutable));
        assert_eq!(remote.find_blob(script.id()).unwrap().content(), b"new");
        assert!(tree.get_path("dir/keep.txt".as_ref()).is_ok());
        assert!(tree.get_name("later.txt").is_none());
    }
}
