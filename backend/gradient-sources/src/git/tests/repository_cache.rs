/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_file;
use super::commit_pack_fetch::ServedRepository;
use super::git_smart_http_subtransport_and_admin_allowlist_tests::{
    TestGitHttpServerResponse, git_operation_credentials_with_admin_allowlist_from_entries,
};
use crate::git::checkout::FetchedCommitInTemporaryBareRepository;
use crate::git::repository_cache::MAX_PACK_FILES;
use crate::git::{RepositoryCache, SubmoduleFetch};
use git2::{Oid, Repository};
use gradient_types::RepositoryUrl;
use std::path::PathBuf;

fn fetch_commit_with_local_credentials(
    cache: &RepositoryCache,
    url: &RepositoryUrl,
    commit: Oid,
) -> anyhow::Result<FetchedCommitInTemporaryBareRepository> {
    cache.fetch_commit(
        url,
        &commit.to_string(),
        SubmoduleFetch::Include,
        &git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"]),
    )
}

fn read_single_file_content(fetched: &FetchedCommitInTemporaryBareRepository) -> String {
    let tree = fetched.fetched_commit_tree().unwrap();
    let blob = fetched
        .repository()
        .find_blob(tree.get_name("file").unwrap().id())
        .unwrap();
    String::from_utf8(blob.content().to_vec()).unwrap()
}

fn all_cached_file_paths(cache: &RepositoryCache) -> Vec<PathBuf> {
    cache
        .repositories
        .lock()
        .unwrap()
        .iter()
        .flat_map(|kept| std::fs::read_dir(kept.directory.path()).unwrap())
        .map(|file| file.unwrap().path())
        .collect()
}

#[test]
fn fetches_next_commit_with_only_changed_files() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();

    fetch_commit_with_local_credentials(&cache, &url, served.first).unwrap();
    let next = fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();

    assert_eq!(read_single_file_content(&next), "tip");
    let bodies = server.recorded_http_request_bodies();
    assert!(
        bodies
            .last()
            .unwrap()
            .contains(&format!("have {}", served.first)),
        "{bodies:?}"
    );
}

#[test]
fn fetching_commits_returns_files_of_requested_commit() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();

    for (commit, content) in [
        (served.tip, "tip"),
        (served.first, "first"),
        (served.first, "first"),
        (served.tip, "tip"),
    ] {
        let fetched = fetch_commit_with_local_credentials(&cache, &url, commit).unwrap();
        assert_eq!(read_single_file_content(&fetched), content);
    }
    assert_eq!(server.recorded_http_request_heads().len(), 8);
}

#[test]
fn job_without_credentials_does_not_see_cached_commit() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::RequiresAuthorization);
    let with_password = format!("http://ada:pa55word@127.0.0.1:{}/r.git", server.port)
        .parse()
        .unwrap();
    let cache = RepositoryCache::default();
    fetch_commit_with_local_credentials(&cache, &with_password, served.tip).unwrap();

    let refused = fetch_commit_with_local_credentials(&cache, &url, served.tip);

    assert!(refused.is_err());
    let kept = all_cached_file_paths(&cache);
    assert!(!kept.is_empty());
    for file in kept {
        assert!(matches!(
            file.extension().and_then(|kind| kind.to_str()),
            Some("pack" | "idx")
        ));
        let contents = std::fs::read(file).unwrap();
        assert!(!contents.windows(8).any(|text| text == b"pa55word"));
    }
}

#[test]
fn removed_commit_not_served_from_cache() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();
    fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();

    std::fs::remove_dir_all(served.directory.path().join("objects")).unwrap();
    std::fs::remove_dir_all(served.directory.path().join("refs")).unwrap();
    let repository = Repository::init_bare(served.directory.path()).unwrap();
    commit_file(&repository, "refs/heads/main", "other");

    assert!(fetch_commit_with_local_credentials(&cache, &url, served.tip).is_err());
}

#[test]
fn force_push_removed_kept_commit_fetches_new_commit() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();
    fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();

    std::fs::remove_dir_all(served.directory.path().join("objects")).unwrap();
    std::fs::remove_dir_all(served.directory.path().join("refs")).unwrap();
    let repository = Repository::init_bare(served.directory.path()).unwrap();
    let pushed = commit_file(&repository, "refs/heads/main", "force-pushed");

    let fetched = fetch_commit_with_local_credentials(&cache, &url, pushed).unwrap();
    assert_eq!(read_single_file_content(&fetched), "force-pushed");
}

#[test]
fn fetches_commit_again_when_kept_files_truncated_or_deleted() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let truncate = |file: PathBuf| {
        std::fs::remove_file(&file).unwrap();
        std::fs::write(file, b"PACK").unwrap();
    };
    let delete = |file: PathBuf| std::fs::remove_file(file).unwrap();

    for damage in [&truncate as &dyn Fn(PathBuf), &delete] {
        let cache = RepositoryCache::default();
        fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();
        let kept = all_cached_file_paths(&cache);
        assert!(!kept.is_empty());
        kept.into_iter().for_each(damage);

        let fetched = fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();

        assert_eq!(read_single_file_content(&fetched), "tip");
        assert!(all_cached_file_paths(&cache).is_empty());
    }
}

#[test]
fn concurrent_fetches_of_different_commits_get_own_commit() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();

    std::thread::scope(|scope| {
        for (commit, content) in [(served.first, "first"), (served.tip, "tip")].repeat(4) {
            let (cache, url) = (&cache, &url);
            scope.spawn(move || {
                for _ in 0..5 {
                    let fetched = fetch_commit_with_local_credentials(cache, url, commit).unwrap();
                    assert_eq!(read_single_file_content(&fetched), content);
                }
            });
        }
    });
}

#[test]
fn removes_least_recently_used_over_size_limit() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let measured = RepositoryCache::default();
    fetch_commit_with_local_credentials(&measured, &url, served.tip).unwrap();
    let one_repository: u64 = all_cached_file_paths(&measured)
        .iter()
        .map(|file| file.metadata().unwrap().len())
        .sum();
    let cache = RepositoryCache::with_byte_limit(one_repository * 5 / 2);
    let builds_on_kept_files = |name: &str| {
        let url = format!("http://127.0.0.1:{}/{name}.git", server.port)
            .parse()
            .unwrap();
        fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();
        let bodies = server.recorded_http_request_bodies();
        bodies.last().unwrap().contains("have ")
    };

    assert!(!builds_on_kept_files("a"));
    assert!(!builds_on_kept_files("b"));
    assert!(builds_on_kept_files("a"));
    assert!(!builds_on_kept_files("c"));

    assert!(builds_on_kept_files("a"));
    assert!(!builds_on_kept_files("b"));
}

#[test]
fn kept_repository_submodule_commit_comes_from_server() {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let author = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let gitmodules = repository
        .blob(b"[submodule \"a\"]\npath = a\nurl = ../other.git\n")
        .unwrap();
    let mut tree = repository.treebuilder(None).unwrap();
    tree.insert(".gitmodules", gitmodules, 0o100644).unwrap();
    tree.insert("a", served.tip, 0o160000).unwrap();
    let tree = repository.find_tree(tree.write().unwrap()).unwrap();
    let superproject = repository
        .commit(None, &author, &author, "with submodule", &tree, &[])
        .unwrap();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();
    fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();

    fetch_commit_with_local_credentials(&cache, &url, superproject).unwrap();

    assert!(
        server
            .recorded_http_request_heads()
            .iter()
            .any(|head| head.starts_with("POST /other.git/"))
    );
}

#[test]
fn too_many_packs_not_kept() {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let cache = RepositoryCache::default();

    let kept_packs: Vec<usize> = (0..MAX_PACK_FILES + 2)
        .map(|number| {
            let content = format!("commit {number}");
            let commit = commit_file(&repository, "refs/heads/main", &content);
            let fetched = fetch_commit_with_local_credentials(&cache, &url, commit).unwrap();
            assert_eq!(read_single_file_content(&fetched), content);
            all_cached_file_paths(&cache)
                .iter()
                .filter(|file| file.extension().is_some_and(|kind| kind == "pack"))
                .count()
        })
        .collect();

    assert_eq!(kept_packs[MAX_PACK_FILES - 1..], [MAX_PACK_FILES, 0, 1]);
}
