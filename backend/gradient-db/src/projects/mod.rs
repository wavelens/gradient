/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod caches;
pub mod derivations;
pub mod workers;

use crate::build_request_task::is_build_request_task;
use crate::evaluations::LatestEvaluation;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::permissions::Permission;
use gradient_types::*;
use gradient_wire::types::CredentialScope;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::Query;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, QueryTrait, Select, Value,
};
use std::collections::HashMap;

pub async fn by_name<C: ConnectionTrait>(db: &C, name: &str) -> Result<Option<MProject>, DbErr> {
    EProject::find()
        .filter(CProject::Name.eq(name))
        .one(db)
        .await
}

pub fn reachable_by_user(
    user: UserId,
    api_key_projects: Option<Vec<ProjectId>>,
) -> Select<EProject> {
    let reachable = Query::select()
        .column(CProjectAccess::Project)
        .from(gradient_entity::project_access::Entity)
        .and_where(CProjectAccess::User.eq(user))
        .to_owned();
    EProject::find()
        .filter(CProject::Id.in_subquery(reachable))
        .apply_if(api_key_projects, |query, projects| {
            query.filter(CProject::Id.is_in(projects))
        })
        .order_by_asc(CProject::DisplayName)
        .order_by_asc(CProject::Name)
        .order_by_asc(CProject::Id)
}

pub async fn all_reachable_by_user(
    db: &impl ConnectionTrait,
    user: UserId,
    api_key_projects: Option<Vec<ProjectId>>,
) -> Result<Vec<MProject>, DbErr> {
    reachable_by_user(user, api_key_projects).all(db).await
}

pub fn all_public() -> Select<EProject> {
    EProject::find()
        .filter(CProject::Public.eq(true))
        .order_by_asc(CProject::DisplayName)
        .order_by_asc(CProject::Name)
        .order_by_asc(CProject::Id)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectEvaluationProgressCounts {
    pub running: i64,
    pub waiting: i64,
}

pub async fn get_running_and_waiting_evaluation_counts_by_project_id<C: ConnectionTrait>(
    db: &C,
    project_ids: &[ProjectId],
) -> Result<HashMap<ProjectId, ProjectEvaluationProgressCounts>, DbErr> {
    if project_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let tasks = ETask::find()
        .filter(CTask::Project.is_in(project_ids.to_vec()))
        .all(db)
        .await?;

    let task_ids: Vec<TaskId> = tasks.iter().map(|p| p.id).collect();
    let latest = crate::evaluations::latest_evaluation_status_of_tasks(db, &task_ids).await?;

    let mut per_project: HashMap<ProjectId, ProjectEvaluationProgressCounts> = HashMap::new();
    for task in tasks {
        let Some(&LatestEvaluation { status, .. }) = latest.get(&task.id) else {
            continue;
        };
        if status == EvaluationStatus::Waiting {
            per_project.entry(task.project).or_default().waiting += 1;
        } else if EvaluationStatus::DOING_WORK_STATUSES.contains(&status) {
            per_project.entry(task.project).or_default().running += 1;
        }
    }

    Ok(per_project)
}

pub async fn load_project_allowed_hosts_and_repos<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<CredentialScope, DbErr> {
    load_project_credential_scope(db, project, repository_url_key).await
}

pub async fn load_project_allowed_hosts_and_repos_as_stored<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<CredentialScope, DbErr> {
    load_project_credential_scope(db, project, repository_url_host_port_path).await
}

async fn load_project_credential_scope<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    repository_text: fn(&str) -> Option<String>,
) -> Result<CredentialScope, DbErr> {
    let hosts = EProject::find_by_id(project)
        .select_only()
        .column(CProject::GitCredentialHosts)
        .into_tuple::<Option<Vec<String>>>()
        .one(db)
        .await?
        .flatten();
    let mut tasks = ETask::find()
        .filter(CTask::Project.eq(project))
        .all(db)
        .await?;
    tasks.retain(|task| !is_build_request_task(task));
    let task_ids: Vec<TaskId> = tasks.iter().map(|task| task.id).collect();
    let overrides = crate::fetch_in_chunks(&task_ids, |chunk| async move {
        ETaskFlakeInputOverride::find()
            .filter(CTaskFlakeInputOverride::Task.is_in(chunk))
            .all(db)
            .await
    })
    .await?;
    let urls: Vec<&str> = tasks
        .iter()
        .map(|task| task.repository.as_str())
        .chain(overrides.iter().filter_map(|row| row.url.as_deref()))
        .collect();
    let mut repositories: Vec<String> = urls.iter().copied().filter_map(repository_text).collect();
    repositories.sort();
    repositories.dedup();
    let hosts = match hosts {
        Some(hosts) => hosts,
        None => automatic_git_credential_hosts(db, project, &urls, repository_text).await?,
    };
    Ok(CredentialScope {
        hosts,
        repositories,
    })
}

async fn automatic_git_credential_hosts<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    task_urls: &[&str],
    repository_text: fn(&str) -> Option<String>,
) -> Result<Vec<String>, DbErr> {
    let mut hosts: Vec<String> = EProjectGitHttpsCredential::find()
        .select_only()
        .column(CProjectGitHttpsCredential::Host)
        .filter(CProjectGitHttpsCredential::Project.eq(project))
        .filter(CProjectGitHttpsCredential::TakenFromRepositoryAddress.eq(false))
        .into_tuple()
        .all(db)
        .await?;
    let ssh_hosts = task_urls
        .iter()
        .copied()
        .filter(|url| check_repository_url_is_ssh(url))
        .filter_map(repository_text)
        .filter_map(|text| text.split_once('/').map(|(host, _)| host.to_owned()));
    hosts.extend(ssh_hosts);
    hosts.sort();
    hosts.dedup();
    Ok(hosts)
}

pub async fn set_public<C: ConnectionTrait>(
    db: &C,
    project: MProject,
    public: bool,
) -> Result<MProject, DbErr> {
    let mut active: AProject = project.into();
    active.public = Set(public);
    active.update(db).await
}

pub async fn replace_ssh_key<C: ConnectionTrait>(
    db: &C,
    project: MProject,
    private_key: String,
    public_key: String,
) -> Result<MProject, DbErr> {
    let mut active: AProject = project.into();
    active.private_key = Set(private_key);
    active.public_key = Set(public_key);
    active.update(db).await
}

pub async fn access_of_user<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<MProjectAccess>, DbErr> {
    EProjectAccess::find()
        .filter(CProjectAccess::User.eq(user))
        .all(db)
        .await
}

pub async fn with_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[ProjectId],
) -> Result<Vec<MProject>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        EProject::find()
            .filter(CProject::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await
}

pub async fn access_of_user_in<C: ConnectionTrait>(
    db: &C,
    user: UserId,
    projects: Vec<ProjectId>,
) -> Result<Option<MProjectAccess>, DbErr> {
    EProjectAccess::find()
        .filter(CProjectAccess::User.eq(user))
        .filter(CProjectAccess::Project.is_in(projects))
        .one(db)
        .await
}

pub async fn members_with_role<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    role: RoleId,
) -> Result<Vec<MProjectUser>, DbErr> {
    EProjectUser::find()
        .filter(CProjectUser::Project.eq(project))
        .filter(CProjectUser::Role.eq(role))
        .all(db)
        .await
}

pub async fn count_members_with_role<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    role: RoleId,
) -> Result<u64, DbErr> {
    EProjectUser::find()
        .filter(CProjectUser::Project.eq(project))
        .filter(CProjectUser::Role.eq(role))
        .count(db)
        .await
}

crate::sql! {
    PUBLIC_PROJECTS = "SELECT id FROM project WHERE public = true",
        params = [];

    PROJECTS_FOR_USER = "SELECT DISTINCT project AS id FROM project_access WHERE \"user\" = $1",
        params = [UserId];

    PROJECT_TRIGGER_EVALUATION_USER_ACTIVE_OR_NO_PERMISSION = "SELECT COALESCE(bool_or(u.active), true) AS can_start \
         FROM project_access pa \
         JOIN role r ON r.id = pa.role \
         JOIN \"user\" u ON u.id = pa.\"user\" \
         WHERE pa.project = $1 AND (r.permission & $2) <> 0",
        params = [ProjectId, Int(Permission::TriggerEvaluation.bit())];
}

pub async fn can_start_project_work<C: ConnectionTrait>(
    db: &C,
    trust: &TrustArgs,
    project: ProjectId,
) -> Result<bool, DbErr> {
    if !trust.require_active_evaluator {
        return Ok(true);
    }
    let statement = PROJECT_TRIGGER_EVALUATION_USER_ACTIVE_OR_NO_PERMISSION.bind([
        Value::from(uuid::Uuid::from(project)),
        Value::from(Permission::TriggerEvaluation.bit()),
    ]);
    db.query_one_raw(statement)
        .await?
        .map_or(Ok(true), |row| row.try_get("", "can_start"))
}

pub async fn public_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<ProjectId>, DbErr> {
    db.query_all_raw(PUBLIC_PROJECTS.stmt())
        .await?
        .into_iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "id").map(ProjectId::new))
        .collect()
}

pub async fn ids_reachable_by<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<ProjectId>, DbErr> {
    db.query_all_raw(PROJECTS_FOR_USER.bind([Value::from(uuid::Uuid::from(user))]))
        .await?
        .into_iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "id").map(ProjectId::new))
        .collect()
}

pub async fn names<C: ConnectionTrait>(
    db: &C,
    projects: &[uuid::Uuid],
) -> Result<Vec<(uuid::Uuid, String, String)>, DbErr> {
    crate::fetch_in_chunks(projects, |chunk| async move {
        EProject::find()
            .select_only()
            .column(CProject::Id)
            .column(CProject::Name)
            .column(CProject::DisplayName)
            .filter(CProject::Id.is_in(chunk))
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn project_work_needs_an_active_evaluator_only_with_the_option_and_a_holder() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let owner = crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        let viewer = crate::rows::insert::<EUser, _>(
            &conn,
            MUser {
                id: UserId::now_v7(),
                username: "viewer".into(),
                email: "viewer@example.com".into(),
                ..rows::user()
            },
        )
        .await
        .expect("the viewer is written");
        for role in [rows::admin_role(), rows::view_role()] {
            crate::rows::insert::<ERole, _>(&conn, role)
                .await
                .expect("the role is written");
        }
        let project = crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .expect("the project is written")
            .id;
        let trust = |require_active_evaluator| TrustArgs {
            isolate_projects: false,
            restrict_listings: false,
            require_active_evaluator,
        };
        crate::rows::insert::<EProjectUser, _>(
            &conn,
            MProjectUser {
                id: ProjectUserId::now_v7(),
                user: viewer.id,
                ..rows::project_member(gradient_types::consts::BASE_ROLE_VIEW_ID)
            },
        )
        .await
        .expect("the viewer joins");
        let can_start = async |option| {
            can_start_project_work(&conn, &trust(option), project)
                .await
                .expect("the check loads")
        };
        assert!(can_start(true).await, "nobody holds the permission");

        crate::rows::insert::<EProjectUser, _>(
            &conn,
            rows::project_member(gradient_types::consts::BASE_ROLE_ADMIN_ID),
        )
        .await
        .expect("the owner joins");
        assert!(can_start(true).await, "the holder is active");

        db.execute(&format!(
            "UPDATE \"user\" SET active = false WHERE id = '{}'",
            owner.id
        ))
        .await;
        assert!(!can_start(true).await, "the only holder is deactivated");
        assert!(can_start(false).await, "the option is off");
        db.finish().await;
    }

    #[tokio::test]
    async fn projects_without_a_host_list_use_their_credentials_on_the_hosts_of_their_tasks() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        let project = MProject {
            git_credential_hosts: None,
            ..rows::project()
        };
        let project = crate::rows::insert::<EProject, _>(&conn, project)
            .await
            .expect("the project is written")
            .id;
        let mut build_request = rows::build_request_task(TaskId::now_v7());
        build_request.repository = "git@build-request.example:acme/app".into();
        let task_with_repository = |name: &str, repository: &str| MTask {
            id: TaskId::now_v7(),
            name: name.into(),
            repository: repository.into(),
            ..rows::task()
        };
        let ssh_task = task_with_repository("ssh", "ssh://git@Git.Example:2222/acme/app");
        for task in [
            ssh_task.clone(),
            task_with_repository("same-host", "ssh://git@git.example:2222/acme/other"),
            task_with_repository("https", "https://public.example/acme/app"),
            build_request,
        ] {
            crate::rows::insert::<ETask, _>(&conn, task)
                .await
                .expect("the task is written");
        }
        crate::flake_input_overrides::insert(
            &conn,
            MTaskFlakeInputOverride {
                id: FlakeInputOverrideId::now_v7(),
                task: ssh_task.id,
                input_name: "lib".into(),
                url: Some("git+ssh://git@override.example/lib?ref=main".into()),
                ..Default::default()
            },
        )
        .await
        .expect("the override is written");
        for (host, taken_from_repository_address) in
            [("login.example:8443", false), ("address.example", true)]
        {
            crate::project_git_https_credentials::upsert(
                &conn,
                project,
                host,
                "ci",
                "encrypted".into(),
                None,
                taken_from_repository_address,
            )
            .await
            .expect("the credential is written");
        }

        let scope = load_project_allowed_hosts_and_repos(&conn, project)
            .await
            .expect("the scope loads");
        db.execute("UPDATE project SET git_credential_hosts = '{}'")
            .await;
        let strict_scope = load_project_allowed_hosts_and_repos(&conn, project)
            .await
            .expect("the scope loads");

        assert_eq!(
            scope.hosts,
            ["git.example:2222", "login.example:8443", "override.example"]
        );
        assert_eq!(strict_scope.hosts, Vec::<String>::new());
        assert_eq!(strict_scope.repositories, scope.repositories);
        db.finish().await;
    }

    #[tokio::test]
    async fn test_project_running_and_waiting_evaluation_counts_use_only_latest_evaluation_per_task()
     {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        let project = crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        crate::rows::insert::<ETask, _>(&conn, rows::task())
            .await
            .expect("the task is written");
        let commit = crate::rows::insert::<ECommit, _>(&conn, rows::build_request_commit())
            .await
            .expect("the commit is written");
        for (offset, branch, status) in [
            (0, "main", EvaluationStatus::Waiting),
            (60, "next", EvaluationStatus::Building),
        ] {
            crate::rows::insert::<EEvaluation, _>(
                &conn,
                MEvaluation {
                    commit: commit.id,
                    status,
                    branch: branch.into(),
                    ..rows::eval_at(EvaluationId::now_v7(), offset)
                },
            )
            .await
            .expect("the evaluation is written");
        }

        let counts = get_running_and_waiting_evaluation_counts_by_project_id(&conn, &[project.id])
            .await
            .expect("the counts load");

        assert_eq!(
            counts[&project.id],
            ProjectEvaluationProgressCounts {
                running: 1,
                waiting: 0
            }
        );
        db.finish().await;
    }
}
