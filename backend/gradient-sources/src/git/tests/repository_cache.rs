/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_file;
use super::commit_pack_fetch::{
    ServedRepository, pack_bytes_for_objects, v2_shallow_filter_info_refs,
};
use super::git_smart_http_subtransport_and_admin_allowlist_tests::{
    StartedGitHttpTestServer, TestGitHttpServerResponse,
    git_operation_credentials_with_admin_allowlist_from_entries,
    start_git_http_test_server_with_header_recording,
};
use crate::git::checkout::FetchedCommitInTemporaryBareRepository;
use crate::git::repository_cache::MAX_PACK_FILES;
use crate::git::{FetchCache, RepositoryCache, SubmoduleFetch};
use git2::{Oid, Repository};
use gradient_types::RepositoryUrl;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;

fn empty_cache_in_temp_dir() -> (TempDir, Arc<RepositoryCache>) {
    let directory = TempDir::new().unwrap();
    let cache = RepositoryCache::create_fresh(directory.path().join("repositories")).unwrap();
    (directory, Arc::new(cache))
}

fn fetch_commit_job_for_project(
    cache: &Arc<RepositoryCache>,
    project: Option<&str>,
    url: &RepositoryUrl,
    commit: Oid,
) -> anyhow::Result<FetchedCommitInTemporaryBareRepository> {
    FetchCache::new(Arc::clone(cache), project.map(str::to_owned)).fetch_commit(
        url,
        &commit.to_string(),
        SubmoduleFetch::Include,
        &git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"]),
    )
}

fn fetch_commit_with_local_credentials(
    cache: &Arc<RepositoryCache>,
    url: &RepositoryUrl,
    commit: Oid,
) -> anyhow::Result<FetchedCommitInTemporaryBareRepository> {
    fetch_commit_job_for_project(cache, Some("project"), url, commit)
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
    let (_directory, cache) = empty_cache_in_temp_dir();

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
    let (_directory, cache) = empty_cache_in_temp_dir();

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
    let (_directory, cache) = empty_cache_in_temp_dir();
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
    let (_directory, cache) = empty_cache_in_temp_dir();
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
    let (_directory, cache) = empty_cache_in_temp_dir();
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
        let (_directory, cache) = empty_cache_in_temp_dir();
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
    let (_directory, cache) = empty_cache_in_temp_dir();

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
    let (_measured_directory, measured) = empty_cache_in_temp_dir();
    fetch_commit_with_local_credentials(&measured, &url, served.tip).unwrap();
    let one_repository: u64 = all_cached_file_paths(&measured)
        .iter()
        .map(|file| file.metadata().unwrap().len())
        .sum();
    let (_directory, mut cache) = empty_cache_in_temp_dir();
    Arc::get_mut(&mut cache).unwrap().byte_limit = one_repository * 5 / 2;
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
    let (_directory, cache) = empty_cache_in_temp_dir();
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
    let (_directory, cache) = empty_cache_in_temp_dir();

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

fn add_private_secret_branch(repository: &Repository) -> (Oid, Oid) {
    let commit = commit_file(repository, "refs/heads/private", "secret");
    let tree = repository.find_commit(commit).unwrap().tree().unwrap();
    (commit, tree.get_name("file").unwrap().id())
}

fn make_commit_with_unsent_blob_and_submodule(
    submodule: Option<(&RepositoryUrl, Oid)>,
    unsent_blob: Oid,
) -> (Oid, Vec<u8>) {
    let directory = TempDir::new().unwrap();
    let repository = Repository::init_bare(directory.path()).unwrap();
    let author = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let mut sent = Vec::new();
    let mut raw_tree = Vec::new();
    let mut add_entry = |mode: &str, name: &str, id: Oid| {
        raw_tree.extend(format!("{mode} {name}\0").as_bytes());
        raw_tree.extend(id.as_bytes());
    };
    if let Some((url, commit)) = submodule {
        let url = url.git_connection_url();
        let gitmodules = format!("[submodule \"a\"]\npath = a\nurl = {url}\n");
        let gitmodules = repository.blob(gitmodules.as_bytes()).unwrap();
        add_entry("100644", ".gitmodules", gitmodules);
        add_entry("160000", "a", commit);
        sent.push(gitmodules);
    }
    add_entry("100644", "taken", unsent_blob);
    let objects = repository.odb().unwrap();
    let tree = objects.write(git2::ObjectType::Tree, &raw_tree).unwrap();
    let commit = repository
        .commit(
            None,
            &author,
            &author,
            "commit",
            &repository.find_tree(tree).unwrap(),
            &[],
        )
        .unwrap();
    sent.extend([commit, tree]);
    (commit, pack_bytes_for_objects(&repository, &sent))
}

fn start_fake_git_server_with_fetch_bytes(
    upload_pack_response: Vec<u8>,
) -> (StartedGitHttpTestServer, RepositoryUrl) {
    let server = start_git_http_test_server_with_header_recording(
        TestGitHttpServerResponse::ServeRefAdvertisementAndUploadPackResponse {
            advertisement: v2_shallow_filter_info_refs(),
            upload_pack_response,
        },
    );
    let url = format!("http://127.0.0.1:{}/other.git", server.port)
        .parse()
        .unwrap();
    (server, url)
}

fn read_fetched_blob_text(
    fetched: anyhow::Result<FetchedCommitInTemporaryBareRepository>,
    blob: Oid,
) -> Option<String> {
    let fetched = fetched.ok()?;
    let blob = fetched.repository().find_blob(blob).unwrap();
    Some(String::from_utf8(blob.content().to_vec()).unwrap())
}

#[test]
fn submodule_commit_file_not_served_from_cache() {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let (secret_commit, secret_blob) = add_private_secret_branch(&repository);
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (_directory, cache) = empty_cache_in_temp_dir();
    fetch_commit_job_for_project(&cache, Some("a"), &url, secret_commit).unwrap();

    let (superproject, answer) =
        make_commit_with_unsent_blob_and_submodule(Some((&url, served.tip)), secret_blob);
    let (_other, other_url) = start_fake_git_server_with_fetch_bytes(answer);
    let fetched = fetch_commit_job_for_project(&cache, Some("b"), &other_url, superproject);

    assert_eq!(read_fetched_blob_text(fetched, secret_blob), None);
    let bodies = server.recorded_http_request_bodies();
    assert!(
        !bodies.iter().any(|body| body.contains("have ")),
        "{bodies:?}"
    );
}

#[test]
fn reused_url_does_not_serve_cached_commit_to_other_server_or_job() {
    let served = ServedRepository::with_two_commits();
    let (secret_commit, secret_blob) =
        add_private_secret_branch(&Repository::open(served.directory.path()).unwrap());
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (_directory, cache) = empty_cache_in_temp_dir();
    fetch_commit_job_for_project(&cache, Some("a"), &url, secret_commit).unwrap();

    let unrelated = TempDir::new().unwrap();
    let unrelated = Repository::init_bare(unrelated.path()).unwrap();
    let (changed, changed_url) =
        start_fake_git_server_with_fetch_bytes(pack_bytes_for_objects(&unrelated, &[]));
    cache.repositories.lock().unwrap()[0].key.url = changed_url.git_connection_url().into();
    let fetched = fetch_commit_job_for_project(&cache, Some("b"), &changed_url, secret_commit);

    assert_eq!(read_fetched_blob_text(fetched, secret_blob), None);
    let bodies = changed.recorded_http_request_bodies();
    assert!(
        !bodies.iter().any(|body| body.contains("have ")),
        "{bodies:?}"
    );
}

#[test]
fn submodule_file_not_served_from_main_cache() {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let (secret_commit, secret_blob) = add_private_secret_branch(&repository);
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (submodule, answer) = make_commit_with_unsent_blob_and_submodule(None, secret_blob);
    let (_other, other_url) = start_fake_git_server_with_fetch_bytes(answer);
    let gitmodules = format!(
        "[submodule \"a\"]\npath = a\nurl = {}\n",
        other_url.git_connection_url()
    );
    let gitmodules = repository.blob(gitmodules.as_bytes()).unwrap();
    let author = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let mut tree = repository.treebuilder(None).unwrap();
    tree.insert(".gitmodules", gitmodules, 0o100644).unwrap();
    tree.insert("a", submodule, 0o160000).unwrap();
    let tree = repository.find_tree(tree.write().unwrap()).unwrap();
    let pull_request = repository
        .commit(None, &author, &author, "pull request", &tree, &[])
        .unwrap();

    for project in [Some("b"), None] {
        let (_directory, cache) = empty_cache_in_temp_dir();
        fetch_commit_job_for_project(&cache, Some("a"), &url, secret_commit).unwrap();

        let fetched = fetch_commit_job_for_project(&cache, project, &url, pull_request);

        assert_eq!(
            read_fetched_blob_text(fetched, secret_blob),
            None,
            "{project:?}"
        );
    }
}

#[test]
fn job_without_project_id_keeps_no_repository() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (_directory, cache) = empty_cache_in_temp_dir();

    fetch_commit_job_for_project(&cache, None, &url, served.first).unwrap();
    assert!(all_cached_file_paths(&cache).is_empty());

    fetch_commit_job_for_project(&cache, Some("a"), &url, served.first).unwrap();
    fetch_commit_job_for_project(&cache, None, &url, served.tip).unwrap();
    let bodies = server.recorded_http_request_bodies();
    assert!(
        !bodies.iter().any(|body| body.contains("have ")),
        "{bodies:?}"
    );
}

#[test]
fn failed_read_removes_only_used_entries() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (_directory, cache) = empty_cache_in_temp_dir();
    fetch_commit_job_for_project(&cache, Some("a"), &url, served.first).unwrap();
    for file in all_cached_file_paths(&cache) {
        std::fs::remove_file(file).unwrap();
    }
    fetch_commit_job_for_project(&cache, Some("b"), &url, served.first).unwrap();
    let kept_for_b = all_cached_file_paths(&cache);
    assert!(!kept_for_b.is_empty());

    fetch_commit_job_for_project(&cache, Some("a"), &url, served.first).unwrap();

    assert_eq!(all_cached_file_paths(&cache), kept_for_b);
}

#[test]
fn rate_limited_fetch_with_kept_repository_is_not_repeated() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let (_directory, cache) = empty_cache_in_temp_dir();
    fetch_commit_with_local_credentials(&cache, &url, served.first).unwrap();
    let kept = all_cached_file_paths(&cache);
    let (limited, limited_url) = served.serve(TestGitHttpServerResponse::RateLimitsUploadPack);
    cache.repositories.lock().unwrap()[0].key.url = limited_url.git_connection_url().into();

    let fetched = fetch_commit_with_local_credentials(&cache, &limited_url, served.tip);

    assert!(fetched.is_err());
    assert_eq!(limited.recorded_http_request_heads().len(), 2);
    let bodies = limited.recorded_http_request_bodies();
    assert!(
        bodies.iter().any(|body| body.contains("have ")),
        "{bodies:?}"
    );
    assert_eq!(all_cached_file_paths(&cache), kept);
}

#[test]
fn create_fresh_removes_old_files_and_restricts_permissions() {
    let directory = TempDir::new().unwrap();
    let root = directory.path().join("repositories");
    std::fs::create_dir_all(root.join("gradient-kept-repository-old")).unwrap();
    std::fs::write(root.join("gradient-kept-repository-old/a.pack"), "old").unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o755)).unwrap();

    let cache = Arc::new(RepositoryCache::create_fresh(root.clone()).unwrap());

    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, 0o700);

    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let fetched = fetch_commit_with_local_credentials(&cache, &url, served.tip).unwrap();
    assert!(fetched.repository().path().starts_with(&root));
    assert!(
        all_cached_file_paths(&cache)
            .iter()
            .all(|file| file.starts_with(&root))
    );
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
}
