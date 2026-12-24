/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::ProjectRefusal;
use super::settings::{insert_project_cache_subscription, on_cache_subscription_committed};
use crate::access::{ensure_name_not_reserved, has_cache_permission};
use crate::audit::Audit;
use crate::authorization::ApiKeyContext;
use crate::endpoints::caches::management::{
    cache_creation_refusal, insert_cache_with_upstream_and_admin, is_cache_name_unavailable,
    write_binary_cache_audit_log,
};
use crate::endpoints::tasks::management::{
    create_task_with_triggers, write_task_creation_audit_log,
};
use crate::error::{WebError, WebResult};
use crate::names::{
    CacheDisplayName, MAX_SLUG_NAME_CHARACTER_COUNT, ProjectDisplayName, ProjectName,
    TaskDisplayName, TaskName,
};
use crate::resource::Resource;
use anyhow::Context;
use gradient_api_types::MakeTaskRequest;
use gradient_core::CacheCreationLimit;
use gradient_db::DbContext;
use gradient_db::deliveries::trigger_fire::{TriggerFire, enqueue_trigger_fires};
use gradient_db::reserved_names::{ReservedNameKind, is_reserved_for_others};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_scheduler::Scheduler;
use gradient_sources::generate_signing_key;
use gradient_types::consts::DEFAULT_TASK_WILDCARD;
use gradient_types::permissions::CachePermission;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProjectNames {
    pub name: String,
    pub display_name: String,
}

#[derive(Clone, Copy)]
pub(crate) struct UserWithApiKey<'a> {
    pub user: &'a MUser,
    pub api_key: Option<&'a ApiKeyContext>,
}

pub(crate) struct CreatedTaskAndCacheSubscription {
    pub task: MTask,
    cache: Option<SubscribedCache>,
}

struct SubscribedCache {
    subscription: MProjectCache,
    created_cache: Option<MCache>,
}

pub(crate) async fn is_project_name_unavailable<C: ConnectionTrait>(
    db: &C,
    name: &str,
    user: &MUser,
) -> Result<bool, DbErr> {
    Ok(gradient_db::projects::by_name(db, name).await?.is_some()
        || is_reserved_for_others(db, ReservedNameKind::Project, name, user).await?)
}

pub(crate) async fn resolve_project_names(
    tx: &DatabaseTransaction,
    user: &MUser,
    name: Option<ProjectName>,
    display_name: Option<ProjectDisplayName>,
    repository: Option<&RepositoryUrl>,
) -> WebResult<ProjectNames> {
    let derived = repository.map(repository_names_from_url);
    let name = match (name, &derived) {
        (Some(name), _) => {
            if gradient_db::projects::by_name(tx, name.as_str())
                .await?
                .is_some()
            {
                return Err(WebError::already_exists(Resource::ProjectName));
            }
            ensure_name_not_reserved(tx, ReservedNameKind::Project, name.as_str(), user).await?;
            name.into_inner()
        }
        (None, Some(derived)) => {
            first_available_name(
                &derived.name,
                Resource::ProjectName,
                |candidate| async move { is_project_name_unavailable(tx, &candidate, user).await },
            )
            .await?
        }
        (None, None) => return Err(ProjectRefusal::CreateProjectNameMissing.into()),
    };
    let display_name = match (display_name, derived) {
        (Some(display_name), _) => display_name.trim().to_owned(),
        (None, Some(derived)) => derived.display_name,
        (None, None) => return Err(ProjectRefusal::CreateProjectNameMissing.into()),
    };
    Ok(ProjectNames { name, display_name })
}

pub(crate) fn repository_names_from_url(repository: &RepositoryUrl) -> ProjectNames {
    let last_segment = repository
        .repository_path()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default();
    let repository_name = last_segment.strip_suffix(".git").unwrap_or(last_segment);
    let name = make_slug(repository_name, "project");
    let display_name = ProjectDisplayName::try_from(repository_name.to_owned())
        .map_or_else(|_| name.clone(), ProjectDisplayName::into_inner);
    ProjectNames { name, display_name }
}

fn make_slug(text: &str, fallback: &str) -> String {
    let slug = text
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(MAX_SLUG_NAME_CHARACTER_COUNT).collect();
    match slug.trim_end_matches('-') {
        "" => fallback.to_owned(),
        slug => slug.to_owned(),
    }
}

fn name_for_attempt(base: &str, attempt: usize) -> String {
    if attempt == 1 {
        return base.to_owned();
    }
    let suffix = format!("-{attempt}");
    let kept: String = base
        .chars()
        .take(MAX_SLUG_NAME_CHARACTER_COUNT - suffix.len())
        .collect();
    format!("{}{suffix}", kept.trim_end_matches('-'))
}

pub(crate) async fn first_available_name<F: Future<Output = Result<bool, DbErr>> + Send>(
    base: &str,
    resource: Resource,
    is_taken: impl Fn(String) -> F,
) -> WebResult<String> {
    for attempt in 1..=100 {
        let candidate = name_for_attempt(base, attempt);
        if !is_taken(candidate.clone()).await? {
            return Ok(candidate);
        }
    }
    Err(WebError::already_exists(resource))
}

pub(crate) async fn first_available_task_name(
    tx: &DatabaseTransaction,
    project: ProjectId,
    base: &str,
) -> WebResult<TaskName> {
    let name = first_available_name(base, Resource::TaskName, |candidate| async move {
        Ok(TaskName::try_from(candidate.clone()).is_err()
            || gradient_db::tasks::by_name(tx, project, &candidate)
                .await?
                .is_some())
    })
    .await?;
    Ok(TaskName::try_from(name)?)
}

pub(crate) async fn create_repository_task_cache_and_evaluation(
    tx: &DatabaseTransaction,
    db: &DbContext,
    cache_creation_limit: &dyn CacheCreationLimit,
    audit: &Audit,
    caller: UserWithApiKey<'_>,
    project: &MProject,
    repository_url: String,
) -> WebResult<CreatedTaskAndCacheSubscription> {
    let task = create_task_with_triggers(
        tx,
        db,
        audit,
        Some(caller.user.id),
        project,
        MakeTaskRequest {
            name: Some(first_available_task_name(tx, project.id, &project.name).await?),
            display_name: Some(TaskDisplayName::try_from(project.display_name.clone())?),
            description: String::new(),
            repository: repository_url,
            wildcard: DEFAULT_TASK_WILDCARD.to_owned(),
            concurrency: None,
            wait_for_workers: None,
            retry_failed_builds: None,
            sign_outputs: None,
            multi_node_evaluation: None,
            exec_enabled: None,
            restrict_evaluation_fetches: None,
            extra_allowed_uri_prefixes: None,
            triggers: None,
            git_host_connection: None,
            report_status: None,
            kind: None,
            channel_branch: None,
        },
    )
    .await?;
    let cache = ensure_writable_cache(tx, db, cache_creation_limit, caller, project).await?;
    queue_first_evaluation(tx, &task).await?;
    Ok(CreatedTaskAndCacheSubscription { task, cache })
}

async fn ensure_writable_cache(
    tx: &DatabaseTransaction,
    db: &DbContext,
    cache_creation_limit: &dyn CacheCreationLimit,
    caller: UserWithApiKey<'_>,
    project: &MProject,
) -> WebResult<Option<SubscribedCache>> {
    let (cache, created_cache) = match find_oldest_manageable_cache(tx, caller).await? {
        Some(cache) => (cache, None),
        None => {
            match create_cache_for_caller(tx, &db.config, cache_creation_limit, caller).await? {
                Some(cache) => (cache.clone(), Some(cache)),
                None => return Ok(None),
            }
        }
    };
    let subscription =
        insert_project_cache_subscription(tx, project, &cache, CacheSubscriptionMode::ReadWrite)
            .await?;
    Ok(Some(SubscribedCache {
        subscription,
        created_cache,
    }))
}

async fn find_oldest_manageable_cache(
    tx: &DatabaseTransaction,
    UserWithApiKey { user, api_key }: UserWithApiKey<'_>,
) -> WebResult<Option<MCache>> {
    let cache_ids = gradient_db::access::list_cache_ids_where_user_has_permission(
        tx,
        user.id,
        CachePermission::ManageCacheSubscriptions.bit(),
    )
    .await?;
    let mut caches = gradient_db::caches::by_ids(tx, &cache_ids).await?;
    caches.retain(|cache| cache.active);
    caches.sort_by_key(|cache| cache.created_at);
    for cache in caches {
        if has_cache_permission(
            tx,
            user.id,
            cache.id,
            CachePermission::ManageCacheSubscriptions,
            api_key,
        )
        .await?
        {
            return Ok(Some(cache));
        }
    }
    Ok(None)
}

async fn create_cache_for_caller(
    tx: &DatabaseTransaction,
    config: &RuntimeConfig,
    cache_creation_limit: &dyn CacheCreationLimit,
    UserWithApiKey { user, api_key }: UserWithApiKey<'_>,
) -> WebResult<Option<MCache>> {
    if api_key.is_some()
        || cache_creation_refusal(config, cache_creation_limit, user)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let name = first_available_name(
        &make_slug(&user.username, "cache"),
        Resource::CacheName,
        |candidate| async move { is_cache_name_unavailable(tx, &candidate, user).await },
    )
    .await?;
    let display_name = CacheDisplayName::try_from(user.username.clone())
        .map_or_else(|_| name.clone(), CacheDisplayName::into_inner);
    let (private_key, public_key) =
        generate_signing_key(&config.secrets.crypt_file).context("generate signing key")?;
    let cache = insert_cache_with_upstream_and_admin(
        tx,
        MCache {
            id: CacheId::now_v7(),
            name,
            active: true,
            display_name,
            priority: 50,
            public_key,
            private_key,
            created_by: Some(user.id),
            created_at: gradient_types::now(),
            pull_through: true,
            ..Default::default()
        },
    )
    .await?;
    Ok(Some(cache))
}

pub(crate) async fn queue_first_evaluation(
    tx: &DatabaseTransaction,
    task: &MTask,
) -> WebResult<()> {
    let Some(trigger) = gradient_db::triggers::default_of_task(tx, task.id).await? else {
        return Ok(());
    };
    enqueue_trigger_fires(
        tx,
        &[TriggerFire {
            trigger: trigger.id,
            last_fired_at: trigger.last_fired_at,
            requires_force_evaluation: false,
        }],
    )
    .await?;
    Ok(())
}

pub(crate) async fn after_create_from_repository_commit(
    db: &DbContext,
    scheduler: &Scheduler,
    audit: &Audit,
    created: CreatedTaskAndCacheSubscription,
) {
    write_task_creation_audit_log(audit, &created.task).await;
    let Some(cache) = created.cache else {
        return;
    };
    if let Some(new_cache) = &cache.created_cache {
        write_binary_cache_audit_log(audit, new_cache).await;
    }
    on_cache_subscription_committed(db, scheduler, audit, &cache.subscription).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names_of(url: &str) -> ProjectNames {
        repository_names_from_url(
            &url.parse::<RepositoryUrl>()
                .expect("a valid repository URL"),
        )
    }

    #[test]
    fn repository_names_come_from_the_last_path_segment_without_git_suffix() {
        let expected = ProjectNames {
            name: "treefmt-nix".into(),
            display_name: "treefmt-nix".into(),
        };
        assert_eq!(names_of("https://github.com/numtide/treefmt-nix"), expected);
        assert_eq!(
            names_of("https://github.com/numtide/treefmt-nix.git"),
            expected
        );
        assert_eq!(
            names_of("https://github.com/numtide/treefmt-nix/"),
            expected
        );
    }

    #[test]
    fn repository_names_lowercase_the_name_and_keep_the_display_name_spelling() {
        assert_eq!(
            names_of("git@github.com:NixOS/Nixpkgs.git"),
            ProjectNames {
                name: "nixpkgs".into(),
                display_name: "Nixpkgs".into(),
            }
        );
        assert_eq!(
            names_of("ssh://git@git.example.com:2222/group/sub/My_Repo.v2.git"),
            ProjectNames {
                name: "my-repo-v2".into(),
                display_name: "My_Repo.v2".into(),
            }
        );
    }

    #[test]
    fn a_taken_name_gets_a_numbered_suffix_within_the_length_limit() {
        assert_eq!(name_for_attempt("treefmt-nix", 1), "treefmt-nix");
        assert_eq!(name_for_attempt("treefmt-nix", 2), "treefmt-nix-2");

        let long = "a".repeat(MAX_SLUG_NAME_CHARACTER_COUNT);
        let suffixed = name_for_attempt(&long, 12);
        assert_eq!(suffixed.chars().count(), MAX_SLUG_NAME_CHARACTER_COUNT);
        assert!(suffixed.ends_with("a-12"));
    }

    #[test]
    fn a_slug_without_letters_or_digits_falls_back() {
        assert_eq!(make_slug("--Ünïcode--", "cache"), "n-code");
        assert_eq!(make_slug("___", "cache"), "cache");
    }
}
