/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::provisioning::DynError;
use gradient_db::project_git_https_credentials as credentials;
use gradient_types::https_git_url_host::{
    https_host_from_repository_url, normalize_bare_https_git_host,
};
use gradient_types::input::redact_credentials;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QuerySelect};
use std::collections::{BTreeSet, HashMap, HashSet};

const DEFAULT_TOKEN_USERNAME: &str = "x-access-token";
const ACCESS_TOKEN_PREFIXES: [&str; 6] = ["ghp_", "gho_", "ghs_", "ghu_", "github_pat_", "glpat-"];
const SHORTEST_ACCESS_TOKEN_LENGTH: usize = 20;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UrlLogin {
    username: String,
    password: String,
}

enum AddressLoginDecision {
    NoLogin,
    Drop,
    Store { host: String, login: UrlLogin },
    Keep { host: Option<String> },
}

fn read_login_from_url(url: &str) -> AddressLoginDecision {
    if redact_credentials(url) == url {
        return AddressLoginDecision::NoLogin;
    }
    let host = https_host_from_repository_url(url)
        .as_deref()
        .and_then(normalize_bare_https_git_host);
    let has_secret_in_query = url
        .find('?')
        .is_some_and(|start| redact_credentials(&url[start..]) != url[start..]);
    if has_secret_in_query {
        return AddressLoginDecision::Keep { host };
    }
    let transport = url.strip_prefix("git+").unwrap_or(url);
    if transport.starts_with("ssh://") || transport.starts_with("git://") {
        return AddressLoginDecision::Drop;
    }
    let (Some(host), Ok(parsed)) = (host.clone(), url::Url::parse(transport)) else {
        return AddressLoginDecision::Keep { host };
    };
    let decode = gradient_sources::git::decode_percent_encoded_url_user_or_password;
    let username = decode(parsed.username());
    let password = decode(parsed.password().unwrap_or_default());
    let login = match (username.is_empty(), password.is_empty()) {
        (true, true) => return AddressLoginDecision::Keep { host: Some(host) },
        (false, true) if !looks_like_access_token(&username) => return AddressLoginDecision::Drop,
        (false, true) => UrlLogin {
            username: DEFAULT_TOKEN_USERNAME.to_owned(),
            password: username,
        },
        (true, false) => UrlLogin {
            username: DEFAULT_TOKEN_USERNAME.to_owned(),
            password,
        },
        (false, false) => UrlLogin { username, password },
    };
    AddressLoginDecision::Store { host, login }
}

fn looks_like_access_token(username: &str) -> bool {
    ACCESS_TOKEN_PREFIXES
        .iter()
        .any(|prefix| username.starts_with(prefix))
        || username.len() >= SHORTEST_ACCESS_TOKEN_LENGTH
}

struct TaskUrlLogin {
    project: ProjectId,
    task: TaskId,
    flake_input_override: Option<FlakeInputOverrideId>,
    url: String,
    decision: AddressLoginDecision,
}

impl TaskUrlLogin {
    fn new(
        project: ProjectId,
        task: TaskId,
        flake_input_override: Option<FlakeInputOverrideId>,
        url: String,
    ) -> Self {
        let decision = match read_login_from_url(&url) {
            AddressLoginDecision::Store { host, .. }
            | AddressLoginDecision::Keep { host: Some(host) }
                if flake_input_override.is_some() && !url.starts_with("git+") =>
            {
                AddressLoginDecision::Keep { host: Some(host) }
            }
            decision => decision,
        };
        Self {
            project,
            task,
            flake_input_override,
            url,
            decision,
        }
    }
}

pub(crate) async fn move_credentials_from_urls(
    db: &DatabaseTransaction,
    crypt_secret_file: &str,
) -> Result<(), DynError> {
    let addresses = load_urls_with_login(db).await?;
    let mut logins_by_host: HashMap<(ProjectId, String), BTreeSet<UrlLogin>> = HashMap::new();
    for address in &addresses {
        if let AddressLoginDecision::Store { host, login } = &address.decision {
            logins_by_host
                .entry((address.project, host.clone()))
                .or_default()
                .insert(login.clone());
        }
    }

    let mut hosts_with_stored_login = HashSet::new();
    for ((project, host), logins) in logins_by_host {
        if store_url_login_as_credential(db, crypt_secret_file, project, &host, logins).await? {
            hosts_with_stored_login.insert((project, host));
        }
    }

    for address in addresses {
        let kept_host = match &address.decision {
            AddressLoginDecision::NoLogin => continue,
            AddressLoginDecision::Drop => None,
            AddressLoginDecision::Store { host, .. }
                if hosts_with_stored_login.contains(&(address.project, host.clone())) =>
            {
                None
            }
            AddressLoginDecision::Store { host, .. } => Some(host.as_str()),
            AddressLoginDecision::Keep { host } => Some(host.as_deref().unwrap_or_default()),
        };
        match kept_host {
            None => save_urls_without_login(db, address).await?,
            Some(host) => tracing::warn!(
                project_id = %address.project,
                task_id = %address.task,
                host,
                "The repository URL for this task still contains a login. Remove the login from the URL and add it to the Git credentials of the project."
            ),
        }
    }

    Ok(())
}

async fn load_urls_with_login(db: &DatabaseTransaction) -> Result<Vec<TaskUrlLogin>, DynError> {
    let tasks = ETask::find()
        .filter(CTask::Repository.like("%@%"))
        .all(db)
        .await?;
    let overrides = ETaskFlakeInputOverride::find()
        .filter(CTaskFlakeInputOverride::Url.like("%@%"))
        .all(db)
        .await?;
    let project_of_task: HashMap<TaskId, ProjectId> = ETask::find()
        .select_only()
        .column(CTask::Id)
        .column(CTask::Project)
        .filter(CTask::Id.is_in(overrides.iter().map(|row| row.task)))
        .into_tuple()
        .all(db)
        .await?
        .into_iter()
        .collect();
    let mut addresses: Vec<TaskUrlLogin> = tasks
        .into_iter()
        .map(|task| TaskUrlLogin::new(task.project, task.id, None, task.repository))
        .chain(overrides.into_iter().filter_map(|row| {
            let project = *project_of_task.get(&row.task)?;
            Some(TaskUrlLogin::new(project, row.task, Some(row.id), row.url?))
        }))
        .collect();
    addresses.retain(|address| !matches!(address.decision, AddressLoginDecision::NoLogin));
    Ok(addresses)
}

async fn store_url_login_as_credential(
    db: &DatabaseTransaction,
    crypt_secret_file: &str,
    project: ProjectId,
    host: &str,
    logins: BTreeSet<UrlLogin>,
) -> Result<bool, DynError> {
    let stored = credentials::one_for_project_and_host(db, project, host).await?;
    if stored
        .as_ref()
        .is_some_and(|row| !row.taken_from_repository_address)
    {
        return Ok(true);
    }
    let mut logins = logins.into_iter();
    let (Some(login), None) = (logins.next(), logins.next()) else {
        return Ok(false);
    };
    let unchanged = stored.is_some_and(|row| {
        row.username == login.username
            && gradient_sources::decrypt_secret(crypt_secret_file, &row.password)
                .is_ok_and(|password| password.expose() == login.password)
    });
    if !unchanged {
        let encrypted = gradient_sources::encrypt_secret(crypt_secret_file, &login.password)?;
        credentials::upsert(db, project, host, &login.username, encrypted, None, true).await?;
        tracing::info!(
            project_id = %project,
            host,
            "Moved the login of a repository URL into the Git credentials of the project."
        );
    }
    Ok(true)
}

async fn save_urls_without_login(
    db: &DatabaseTransaction,
    address: TaskUrlLogin,
) -> Result<(), DynError> {
    let without_login = redact_credentials(&address.url).into_owned();
    match address.flake_input_override {
        Some(id) => {
            gradient_db::rows::update::<ETaskFlakeInputOverride, _>(
                db,
                ATaskFlakeInputOverride {
                    id: Set(id),
                    url: Set(Some(without_login)),
                    ..Default::default()
                },
            )
            .await?;
            remove_override_url_logins(db, address.task, &address.url).await
        }
        None => {
            gradient_db::rows::update::<ETask, _>(
                db,
                ATask {
                    id: Set(address.task),
                    repository: Set(without_login),
                    ..Default::default()
                },
            )
            .await?;
            strip_login_from_task_urls(db, address.task).await
        }
    }
}

async fn strip_login_from_task_urls(
    db: &DatabaseTransaction,
    task: TaskId,
) -> Result<(), DynError> {
    for column in [CEvaluation::Repository, CEvaluation::BaseRepository] {
        let urls: Vec<String> = EEvaluation::find()
            .select_only()
            .column(column)
            .distinct()
            .filter(CEvaluation::Task.eq(task))
            .filter(column.like("%@%"))
            .into_tuple()
            .all(db)
            .await?;
        for url in urls {
            EEvaluation::update_many()
                .col_expr(column, Expr::value(redact_credentials(&url).into_owned()))
                .filter(CEvaluation::Task.eq(task))
                .filter(column.eq(url))
                .exec(db)
                .await?;
        }
    }
    Ok(())
}

async fn remove_override_url_logins(
    db: &DatabaseTransaction,
    task: TaskId,
    url: &str,
) -> Result<(), DynError> {
    let evaluations = Query::select()
        .column(CEvaluation::Id)
        .from(EEvaluation::default())
        .and_where(CEvaluation::Task.eq(task))
        .to_owned();
    EEvaluationFlakeInputOverride::update_many()
        .col_expr(
            CEvaluationFlakeInputOverride::Url,
            Expr::value(redact_credentials(url).into_owned()),
        )
        .filter(CEvaluationFlakeInputOverride::Url.eq(url))
        .filter(CEvaluationFlakeInputOverride::Evaluation.in_subquery(evaluations))
        .exec(db)
        .await?;
    Ok(())
}
