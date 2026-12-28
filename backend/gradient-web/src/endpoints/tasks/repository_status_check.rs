/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Steps carry at most one action each. Actions that the caller can't run don't appear.

use super::RepositoryFetchStatus;
use super::repository::TaskCommitStatusPostAttempt;
use crate::endpoints::git_host_connections::{
    GitHostConnectionSummary, IncomingWebhookDeliveryResponse,
};
pub use gradient_api_types::{
    TaskGitHostChain, TaskGitHostChainStep, TaskGitHostChainStepAction, TaskGitHostChainStepState,
};
use gradient_entity::incoming_webhook_delivery::DeliveryResult;
use gradient_git_host::repository_fit::repository_host;
use gradient_types::GitHostType;
use gradient_types::triggers::TriggerType;

pub(crate) struct TaskRepositoryStatusCheckInput<'a> {
    pub(crate) repository: &'a str,
    pub(crate) fetch: Option<&'a RepositoryFetchStatus>,
    pub(crate) connection: Option<&'a GitHostConnectionSummary>,
    pub(crate) connection_has_access_token: bool,
    pub(crate) installation_suspended: bool,
    pub(crate) github_app_has_no_access: bool,
    pub(crate) total_task_count_for_connection: u64,
    pub(crate) available_connections: &'a [GitHostConnectionSummary],
    pub(crate) report_status: bool,
    pub(crate) newest_delivery: Option<&'a IncomingWebhookDeliveryResponse>,
    pub(crate) missing_trigger_type: Option<TriggerType>,
    pub(crate) newest_status_post: Option<&'a TaskCommitStatusPostAttempt>,
    pub(crate) can_edit_task: bool,
    pub(crate) can_manage_integrations: bool,
    pub(crate) can_create_connection: bool,
    pub(crate) github_app_configured: bool,
    pub(crate) can_install_github_app: bool,
    pub(crate) github_app_installed: bool,
}

struct RepositoryOnHost {
    host: String,
    owner: String,
    name: String,
}

fn step(
    state: TaskGitHostChainStepState,
    detail: impl Into<String>,
    action: Option<TaskGitHostChainStepAction>,
) -> TaskGitHostChainStep {
    TaskGitHostChainStep {
        state,
        detail: detail.into(),
        at: None,
        action,
    }
}

fn off(detail: &str) -> TaskGitHostChainStep {
    step(TaskGitHostChainStepState::Off, detail, None)
}

fn read_repository(repository: &str) -> Option<RepositoryOnHost> {
    let host = repository_host(repository)?;
    let (owner, name) = gradient_ci::parse_owner_repo(repository)?;
    Some(RepositoryOnHost { host, owner, name })
}

fn guess_git_host_type(host: &str) -> Option<GitHostType> {
    match host {
        "github.com" => Some(GitHostType::GitHub),
        "gitlab.com" => Some(GitHostType::GitLab),
        "codeberg.org" => Some(GitHostType::Forgejo),
        "gitea.com" => Some(GitHostType::Gitea),
        _ => None,
    }
}

fn is_github_app_installation(connection: &GitHostConnectionSummary) -> bool {
    connection.git_host_type == GitHostType::GitHub.as_path_segment()
        && connection.account_login.is_some()
}

fn connection_label(connection: &GitHostConnectionSummary) -> String {
    match &connection.account_login {
        Some(account) => format!("{} ({account})", connection.display_name),
        None => connection.display_name.clone(),
    }
}

fn repository_step(
    input: &TaskRepositoryStatusCheckInput<'_>,
    repository: Option<&RepositoryOnHost>,
) -> TaskGitHostChainStep {
    let edit = input
        .can_edit_task
        .then_some(TaskGitHostChainStepAction::EditRepositoryUrl);
    match repository {
        Some(repository) => match input.fetch.filter(|fetch| fetch.failed) {
            Some(fetch) => TaskGitHostChainStep {
                at: Some(fetch.checked_at),
                ..step(
                    TaskGitHostChainStepState::Failing,
                    match &fetch.error {
                        Some(error) => format!("Repository fetch failed: {error}"),
                        None => format!(
                            "Cannot fetch {}/{} from {}",
                            repository.owner, repository.name, repository.host
                        ),
                    },
                    edit,
                )
            },
            None => step(
                TaskGitHostChainStepState::Ok,
                format!(
                    "{}/{} on {}",
                    repository.owner, repository.name, repository.host
                ),
                None,
            ),
        },
        None => step(
            TaskGitHostChainStepState::Failing,
            format!(
                "Cannot read host, owner and repository from {}",
                input.repository
            ),
            edit,
        ),
    }
}

fn connection_step(
    input: &TaskRepositoryStatusCheckInput<'_>,
    repository: &RepositoryOnHost,
) -> TaskGitHostChainStep {
    let select = input
        .can_edit_task
        .then_some(TaskGitHostChainStepAction::SelectConnection);
    if let Some(connection) = input.connection {
        return match connection
            .repository_fit
            .as_ref()
            .filter(|fit| !fit.can_be_selected)
        {
            Some(misfit) => step(
                TaskGitHostChainStepState::Failing,
                misfit.reason.clone().unwrap_or_default(),
                select,
            ),
            None => step(
                TaskGitHostChainStepState::Ok,
                connection_label(connection),
                None,
            ),
        };
    }
    let fitting: Vec<&GitHostConnectionSummary> = input
        .available_connections
        .iter()
        .filter(|c| c.repository_fit.as_ref().is_some_and(|fit| fit.fits))
        .collect();
    match fitting.as_slice() {
        [only] => step(
            TaskGitHostChainStepState::Attention,
            format!(
                "{}: connection match, but no selection",
                connection_label(only)
            ),
            select,
        ),
        [_, ..] => step(
            TaskGitHostChainStepState::Attention,
            format!("{} matching connections, none selected", fitting.len()),
            select,
        ),
        [] if repository.host == "github.com" && !input.github_app_configured => step(
            TaskGitHostChainStepState::Attention,
            "No GitHub App, instance admin can configure",
            None,
        ),
        [] if repository.host == "github.com" && input.github_app_installed => step(
            TaskGitHostChainStepState::Attention,
            format!(
                "GitHub App installed on {}, but the project has no repository grant for it",
                repository.owner
            ),
            None,
        ),
        [] if repository.host == "github.com" && input.can_install_github_app => step(
            TaskGitHostChainStepState::Attention,
            format!("GitHub App not installed ({})", repository.owner),
            Some(TaskGitHostChainStepAction::InstallGithubApp {
                account: repository.owner.clone(),
            }),
        ),
        [] if repository.host == "github.com" => step(
            TaskGitHostChainStepState::Attention,
            format!(
                "GitHub App not installed on {} - instance admin can install",
                repository.owner
            ),
            None,
        ),
        [] => step(
            TaskGitHostChainStepState::Attention,
            format!("No connection to {}", repository.host),
            input
                .available_connections
                .iter()
                .find_map(|connection| {
                    Some(TaskGitHostChainStepAction::AddAllowedRepositoryHost {
                        connection: connection.id,
                        host: connection
                            .repository_fit
                            .as_ref()?
                            .missing_allowed_host
                            .clone()?,
                    })
                })
                .or_else(|| {
                    input.can_create_connection.then(|| {
                        TaskGitHostChainStepAction::CreateConnection {
                            git_host_type: guess_git_host_type(&repository.host)
                                .map(|t| t.as_path_segment().to_owned()),
                            base_url: format!("https://{}", repository.host),
                        }
                    })
                }),
        ),
    }
}

fn delivery_state(delivery: &IncomingWebhookDeliveryResponse) -> TaskGitHostChainStepState {
    if delivery.status_code >= 400 || delivery.result == DeliveryResult::Refused {
        TaskGitHostChainStepState::Failing
    } else if delivery.result == DeliveryResult::NoMatchingTask {
        TaskGitHostChainStepState::Attention
    } else {
        TaskGitHostChainStepState::Ok
    }
}

fn delivery_outcome(delivery: &IncomingWebhookDeliveryResponse) -> String {
    let result = match delivery.result {
        DeliveryResult::Queued => "queued an evaluation",
        DeliveryResult::Skipped => "skipped",
        DeliveryResult::NoMatchingTask => "matched no task",
        DeliveryResult::Ignored => "ignored",
        DeliveryResult::Refused => "refused",
    };
    match &delivery.detail {
        Some(detail) => format!("{} event {result}: {detail}", delivery.event),
        None => format!("{} event {result}", delivery.event),
    }
}

fn webhook_action(
    input: &TaskRepositoryStatusCheckInput<'_>,
    connection: &GitHostConnectionSummary,
) -> Option<TaskGitHostChainStepAction> {
    if input.can_manage_integrations && input.connection_has_access_token {
        Some(TaskGitHostChainStepAction::InstallWebhook)
    } else {
        connection
            .webhook_url
            .clone()
            .map(|webhook_url| TaskGitHostChainStepAction::AddWebhookOnHost { webhook_url })
    }
}

fn secret_mismatch_action(
    input: &TaskRepositoryStatusCheckInput<'_>,
    connection: &GitHostConnectionSummary,
) -> Option<TaskGitHostChainStepAction> {
    if input.can_manage_integrations && input.connection_has_access_token {
        return Some(TaskGitHostChainStepAction::InstallWebhook);
    }
    if !connection.can_manage || connection.managed {
        return None;
    }
    Some(match input.total_task_count_for_connection {
        0 | 1 => TaskGitHostChainStepAction::ChangeWebhookSecret,
        _ => TaskGitHostChainStepAction::OpenConnectionSharedByTasks {
            task_count: connection.task_count,
        },
    })
}

fn secret_mismatch_detail(
    input: &TaskRepositoryStatusCheckInput<'_>,
    connection: &GitHostConnectionSummary,
) -> String {
    let visible_task_count = connection.task_count;
    let used_in_hidden_projects = input.total_task_count_for_connection > visible_task_count;
    let mut parts = vec!["Refused last delivery: webhook secret does not match".to_owned()];
    if input.total_task_count_for_connection > 1 {
        if visible_task_count > 1 {
            parts.push(format!("{visible_task_count} tasks share this connection"));
        }
        if used_in_hidden_projects {
            parts.push("Other projects use this connection too".to_owned());
        }
    }
    parts.join(". ")
}

fn add_trigger_action(
    input: &TaskRepositoryStatusCheckInput<'_>,
    delivery: &IncomingWebhookDeliveryResponse,
) -> Option<TaskGitHostChainStepAction> {
    let trigger_type = input.missing_trigger_type?;
    (input.can_edit_task && delivery.result == DeliveryResult::NoMatchingTask)
        .then_some(TaskGitHostChainStepAction::AddTrigger { trigger_type })
}

fn incoming_events_step(
    input: &TaskRepositoryStatusCheckInput<'_>,
    connection: &GitHostConnectionSummary,
) -> TaskGitHostChainStep {
    if !connection.receives_events {
        return off("Connection doesn't receive events");
    }
    if input.installation_suspended {
        return step(
            TaskGitHostChainStepState::Failing,
            "The suspended GitHub App can't send events for this account.",
            None,
        );
    }
    if input.github_app_has_no_access {
        return step(
            TaskGitHostChainStepState::Failing,
            "The GitHub App can't access this repository. No events arrive. Add the repository to the installation of the GitHub App.",
            None,
        );
    }
    let github_app = is_github_app_installation(connection);
    let refused_after_last_delivery = connection.last_refused_signature_at.filter(|refused| {
        connection
            .last_delivery
            .as_ref()
            .is_none_or(|delivery| delivery.created_at < *refused)
    });
    if let Some(refused_at) = refused_after_last_delivery {
        return TaskGitHostChainStep {
            at: Some(refused_at),
            ..step(
                TaskGitHostChainStepState::Failing,
                secret_mismatch_detail(input, connection),
                (!github_app)
                    .then(|| secret_mismatch_action(input, connection))
                    .flatten(),
            )
        };
    }
    match input.newest_delivery {
        Some(delivery) => TaskGitHostChainStep {
            at: Some(delivery.created_at),
            ..step(
                delivery_state(delivery),
                delivery_outcome(delivery),
                add_trigger_action(input, delivery),
            )
        },
        None if github_app => step(
            TaskGitHostChainStepState::Attention,
            "No events from GitHub",
            None,
        ),
        None => step(
            TaskGitHostChainStepState::Attention,
            "No webhook events yet",
            webhook_action(input, connection),
        ),
    }
}

fn commit_status_step(
    input: &TaskRepositoryStatusCheckInput<'_>,
    connection: &GitHostConnectionSummary,
) -> TaskGitHostChainStep {
    if !connection.reports_status {
        return off("Connection doesn't report commit status");
    }
    if !input.report_status {
        return step(
            TaskGitHostChainStepState::Off,
            "Off for this task",
            input
                .can_edit_task
                .then_some(TaskGitHostChainStepAction::TurnOnReportStatus),
        );
    }
    let test = input
        .can_edit_task
        .then_some(TaskGitHostChainStepAction::TestStatusReport);
    match input.newest_status_post {
        Some(post) if post.success => TaskGitHostChainStep {
            at: Some(post.delivered_at),
            ..step(
                TaskGitHostChainStepState::Ok,
                format!("Last posted {} status", post.event),
                None,
            )
        },
        Some(post) => TaskGitHostChainStep {
            at: Some(post.delivered_at),
            ..step(
                TaskGitHostChainStepState::Failing,
                match (&post.error_message, post.response_status) {
                    (Some(error), _) => format!("Last status post failed: {error}"),
                    (None, Some(status)) => {
                        format!("Last status post failed with HTTP {status}")
                    }
                    (None, None) => "Last status post failed".to_owned(),
                },
                test,
            )
        },
        None => step(
            TaskGitHostChainStepState::Attention,
            "No commit status posted yet",
            test,
        ),
    }
}

pub(crate) fn check_task_repository_readable_git_host_webhook_and_commit_status(
    input: &TaskRepositoryStatusCheckInput<'_>,
) -> TaskGitHostChain {
    let repository = read_repository(input.repository);
    let repository_step = repository_step(input, repository.as_ref());
    let Some(repository) = repository else {
        return TaskGitHostChain {
            repository: repository_step,
            connection: off("Readable repository URL required"),
            incoming_events: off("Connection required"),
            commit_status: off("Connection required"),
        };
    };
    let connection_step = connection_step(input, &repository);
    let usable_connection = input
        .connection
        .filter(|_| connection_step.state == TaskGitHostChainStepState::Ok);
    let (incoming_events, commit_status) = match usable_connection {
        Some(connection) => (
            incoming_events_step(input, connection),
            commit_status_step(input, connection),
        ),
        None => (off("Connection required"), off("Connection required")),
    };
    TaskGitHostChain {
        repository: repository_step,
        connection: connection_step,
        incoming_events,
        commit_status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::git_host_connections::{
        RepositoryFit, repository_fit_for_git_host_connection,
    };
    use TaskGitHostChainStepState::*;
    use gradient_fixtures::test_date;
    use gradient_types::git_host::GitHostConnectionOwner;
    use gradient_types::ids::{GitHostConnectionId, IncomingWebhookDeliveryId};

    const GITEA_REPOSITORY: &str = "https://git.example.com/acme/app.git";

    fn connection(fits: bool) -> GitHostConnectionSummary {
        GitHostConnectionSummary {
            id: GitHostConnectionId::nil(),
            owner: GitHostConnectionOwner::Instance,
            name: "gitea".to_owned(),
            display_name: "Gitea".to_owned(),
            git_host_type: "gitea".to_owned(),
            base_url: Some("https://git.example.com".to_owned()),
            allowed_repository_hosts: Vec::new(),
            receives_events: true,
            reports_status: true,
            can_manage: true,
            managed: false,
            account_login: None,
            pending_approval: false,
            github_installation_id: None,
            webhook_url: Some("https://ci.example.com/api/v1/hooks/gitea/gitea".to_owned()),
            access_token_expires_at: None,
            access_token_refreshes_automatically: false,
            oauth2_sign_in: false,
            last_delivery: None,
            refused_signature_count: 0,
            last_refused_signature_at: None,
            last_status_post: None,
            task_count: 0,
            repository_fit: Some(RepositoryFit {
                fits,
                can_be_selected: fits,
                reason: (!fits).then(|| "Different host".to_owned()),
                linked_account_can_grant: false,
                missing_allowed_host: None,
            }),
            auto_add_project: None,
            auto_add_task_defaults: None,
        }
    }

    fn delivery() -> IncomingWebhookDeliveryResponse {
        IncomingWebhookDeliveryResponse {
            id: IncomingWebhookDeliveryId::nil(),
            event: "push".to_owned(),
            status_code: 200,
            result: DeliveryResult::Queued,
            detail: None,
            repository: Some("acme/app".to_owned()),
            tasks_scanned: 1,
            queued: 1,
            created_at: test_date(),
        }
    }

    fn input<'a>(
        repository: &'a str,
        connection: Option<&'a GitHostConnectionSummary>,
        available_connections: &'a [GitHostConnectionSummary],
    ) -> TaskRepositoryStatusCheckInput<'a> {
        TaskRepositoryStatusCheckInput {
            repository,
            fetch: None,
            connection,
            connection_has_access_token: true,
            installation_suspended: false,
            github_app_has_no_access: false,
            total_task_count_for_connection: 1,
            available_connections,
            report_status: true,
            newest_delivery: None,
            missing_trigger_type: None,
            newest_status_post: None,
            can_edit_task: true,
            can_manage_integrations: true,
            can_create_connection: true,
            github_app_configured: true,
            can_install_github_app: true,
            github_app_installed: false,
        }
    }

    #[test]
    fn unreadable_repository_fails_and_turns_off_the_rest() {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            "not a url",
            None,
            &[],
        ));
        assert_eq!(chain.repository.state, Failing);
        assert_eq!(
            chain.repository.action,
            Some(TaskGitHostChainStepAction::EditRepositoryUrl)
        );
        assert_eq!(chain.connection.state, Off);
        assert_eq!(chain.incoming_events.state, Off);
        assert_eq!(chain.commit_status.state, Off);
    }

    #[test]
    fn single_fitting_connection_asks_to_be_selected() {
        let available = [connection(true), connection(false)];
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            GITEA_REPOSITORY,
            None,
            &available,
        ));
        assert_eq!(chain.repository.state, Ok);
        assert_eq!(chain.connection.state, Attention);
        assert_eq!(
            chain.connection.action,
            Some(TaskGitHostChainStepAction::SelectConnection)
        );
        assert_eq!(chain.incoming_events.state, Off);
    }

    #[test]
    fn github_repository_without_installation_asks_to_install_the_app() {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            "github:acme/app",
            None,
            &[],
        ));
        assert_eq!(chain.connection.state, Attention);
        assert_eq!(
            chain.connection.action,
            Some(TaskGitHostChainStepAction::InstallGithubApp {
                account: "acme".to_owned()
            })
        );
    }

    #[test]
    fn github_repository_with_an_installation_the_project_may_not_use_asks_for_a_grant_and_not_a_new_install()
     {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                github_app_installed: true,
                ..input("github:acme/app", None, &[])
            },
        );
        assert_eq!(chain.connection.state, Attention);
        assert_eq!(chain.connection.action, None);
        assert!(chain.connection.detail.contains("no repository grant"));
    }

    #[test]
    fn github_repository_without_installation_names_the_instance_admin_when_the_caller_may_not_install()
     {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                can_install_github_app: false,
                ..input("github:acme/app", None, &[])
            },
        );
        assert_eq!(chain.connection.state, Attention);
        assert_eq!(chain.connection.action, None);
        assert!(
            chain
                .connection
                .detail
                .contains("instance admin can install")
        );
    }

    #[test]
    fn github_repository_on_a_server_without_github_app_offers_no_install() {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                github_app_configured: false,
                ..input("github:acme/app", None, &[])
            },
        );
        assert_eq!(chain.connection.state, Attention);
        assert_eq!(chain.connection.action, None);
        assert!(chain.connection.detail.contains("No GitHub App"));
    }

    #[test]
    fn github_repository_over_ssh_on_port_443_without_installation_asks_to_install_the_app() {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            "git+ssh://git@ssh.github.com:443/acme/app.git",
            None,
            &[],
        ));
        assert_eq!(
            chain.connection.action,
            Some(TaskGitHostChainStepAction::InstallGithubApp {
                account: "acme".to_owned()
            })
        );
    }

    #[test]
    fn unknown_host_without_connection_offers_to_create_one() {
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            GITEA_REPOSITORY,
            None,
            &[],
        ));
        assert_eq!(
            chain.connection.action,
            Some(TaskGitHostChainStepAction::CreateConnection {
                git_host_type: None,
                base_url: "https://git.example.com".to_owned(),
            })
        );
    }

    #[test]
    fn connection_with_a_missing_allowed_host_asks_to_add_the_host_to_it() {
        let mut sibling = connection(false);
        sibling
            .repository_fit
            .as_mut()
            .unwrap()
            .missing_allowed_host = Some("ssh.example.com".to_owned());
        let available = [connection(false), sibling.clone()];
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            "ssh://git@ssh.example.com:2222/acme/app.git",
            None,
            &available,
        ));
        assert_eq!(
            chain.connection.action,
            Some(TaskGitHostChainStepAction::AddAllowedRepositoryHost {
                connection: sibling.id,
                host: "ssh.example.com".to_owned(),
            })
        );
    }

    #[test]
    fn misfitting_selected_connection_fails() {
        let selected = connection(false);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            GITEA_REPOSITORY,
            Some(&selected),
            &[],
        ));
        assert_eq!(chain.connection.state, Failing);
        assert_eq!(chain.connection.detail, "Different host");
        assert_eq!(chain.incoming_events.state, Off);
    }

    #[test]
    fn selected_connection_without_base_url_fails_and_is_not_suggested() {
        let fit = repository_fit_for_git_host_connection(
            GITEA_REPOSITORY,
            &gradient_types::MGitHostConnection {
                git_host_type: gradient_types::GitHostType::Gitea,
                base_url: None,
                ..Default::default()
            },
        );
        assert!(!fit.fits && !fit.can_be_selected, "{fit:?}");
        let mut without_host_url = connection(false);
        without_host_url.base_url = None;
        without_host_url.repository_fit = Some(fit.clone());
        let selected = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            GITEA_REPOSITORY,
            Some(&without_host_url),
            &[],
        ));
        let available = [without_host_url.clone()];
        let suggested = check_task_repository_readable_git_host_webhook_and_commit_status(&input(
            GITEA_REPOSITORY,
            None,
            &available,
        ));
        assert_eq!(selected.connection.state, Failing);
        assert_eq!(Some(selected.connection.detail), fit.reason);
        assert!(
            !suggested.connection.detail.contains("fits"),
            "{}",
            suggested.connection.detail
        );
    }

    #[test]
    fn report_status_off_offers_to_turn_it_on() {
        let selected = connection(true);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                report_status: false,
                ..input(GITEA_REPOSITORY, Some(&selected), &[])
            },
        );
        assert_eq!(chain.commit_status.state, Off);
        assert_eq!(
            chain.commit_status.action,
            Some(TaskGitHostChainStepAction::TurnOnReportStatus)
        );
    }

    #[test]
    fn refused_signature_after_last_delivery_fails() {
        let mut selected = connection(true);
        selected.last_delivery = Some(delivery());
        selected.last_refused_signature_at = Some(test_date() + chrono::Duration::minutes(1));
        let newest = delivery();
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                newest_delivery: Some(&newest),
                ..input(GITEA_REPOSITORY, Some(&selected), &[])
            },
        );
        assert_eq!(chain.incoming_events.state, Failing);
        assert_eq!(chain.incoming_events.at, selected.last_refused_signature_at);
        assert_eq!(
            chain.incoming_events.action,
            Some(TaskGitHostChainStepAction::InstallWebhook)
        );
    }

    #[test]
    fn refused_signature_without_access_token_offers_to_change_the_secret() {
        let mut selected = connection(true);
        selected.last_refused_signature_at = Some(test_date());
        let without_token = TaskRepositoryStatusCheckInput {
            connection_has_access_token: false,
            ..input(GITEA_REPOSITORY, Some(&selected), &[])
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&without_token)
                .incoming_events
                .action,
            Some(TaskGitHostChainStepAction::ChangeWebhookSecret)
        );
        let unmanageable_connection = GitHostConnectionSummary {
            can_manage: false,
            ..selected.clone()
        };
        let unmanageable = TaskRepositoryStatusCheckInput {
            connection: Some(&unmanageable_connection),
            ..without_token
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&unmanageable)
                .incoming_events
                .action,
            None
        );
        let declared_connection = GitHostConnectionSummary {
            managed: true,
            ..selected.clone()
        };
        let declared = TaskRepositoryStatusCheckInput {
            connection: Some(&declared_connection),
            ..without_token
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&declared)
                .incoming_events
                .action,
            None
        );
    }

    #[test]
    fn refused_webhook_secret_on_connection_used_by_several_tasks_makes_incoming_events_step_offer_shared_connection_link_and_name_task_count()
     {
        let mut selected = connection(true);
        selected.last_refused_signature_at = Some(test_date());
        selected.task_count = 3;
        let shared = TaskRepositoryStatusCheckInput {
            connection_has_access_token: false,
            total_task_count_for_connection: 3,
            ..input(GITEA_REPOSITORY, Some(&selected), &[])
        };
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&shared);
        assert_eq!(
            chain.incoming_events.action,
            Some(TaskGitHostChainStepAction::OpenConnectionSharedByTasks { task_count: 3 })
        );
        assert_eq!(
            chain.incoming_events.detail,
            "Refused last delivery: webhook secret does not match. 3 tasks share this connection"
        );
        let unmanageable_connection = GitHostConnectionSummary {
            can_manage: false,
            ..selected.clone()
        };
        let unmanageable = TaskRepositoryStatusCheckInput {
            connection: Some(&unmanageable_connection),
            ..shared
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&unmanageable)
                .incoming_events
                .action,
            None
        );
    }

    #[test]
    fn show_only_visible_task_count_for_webhook_secret_refusal_on_connection_that_hidden_projects_also_use()
     {
        let mut selected = connection(true);
        selected.last_refused_signature_at = Some(test_date());
        selected.task_count = 2;
        let shared = TaskRepositoryStatusCheckInput {
            connection_has_access_token: false,
            total_task_count_for_connection: 5,
            ..input(GITEA_REPOSITORY, Some(&selected), &[])
        };
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&shared);
        assert_eq!(
            chain.incoming_events.action,
            Some(TaskGitHostChainStepAction::OpenConnectionSharedByTasks { task_count: 2 })
        );
        assert_eq!(
            chain.incoming_events.detail,
            "Refused last delivery: webhook secret does not match. 2 tasks share this connection. Other projects use this connection too"
        );

        let only_this_task = GitHostConnectionSummary {
            task_count: 1,
            ..selected.clone()
        };
        let hidden_only = TaskRepositoryStatusCheckInput {
            connection: Some(&only_this_task),
            ..shared
        };
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&hidden_only);
        assert_eq!(
            chain.incoming_events.detail,
            "Refused last delivery: webhook secret does not match. Other projects use this connection too"
        );
        assert_eq!(
            chain.incoming_events.action,
            Some(TaskGitHostChainStepAction::OpenConnectionSharedByTasks { task_count: 1 })
        );
    }

    #[test]
    fn delivery_after_refused_signature_is_ok() {
        let mut selected = connection(true);
        selected.last_refused_signature_at = Some(test_date() - chrono::Duration::minutes(1));
        selected.last_delivery = Some(delivery());
        let newest = delivery();
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                newest_delivery: Some(&newest),
                ..input(GITEA_REPOSITORY, Some(&selected), &[])
            },
        );
        assert_eq!(chain.incoming_events.state, Ok);
        assert_eq!(
            chain.incoming_events.detail,
            "push event queued an evaluation"
        );
    }

    #[test]
    fn a_blocked_github_app_fails_the_events_step_despite_an_earlier_delivery() {
        let selected = connection(true);
        let newest = delivery();
        for (installation_suspended, github_app_has_no_access, reason) in [
            (true, false, "suspended"),
            (false, true, "can't access this repository"),
        ] {
            let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
                &TaskRepositoryStatusCheckInput {
                    newest_delivery: Some(&newest),
                    installation_suspended,
                    github_app_has_no_access,
                    ..input(GITEA_REPOSITORY, Some(&selected), &[])
                },
            );
            assert_eq!(chain.incoming_events.state, Failing);
            assert!(chain.incoming_events.detail.contains(reason));
        }
    }

    fn failed_fetch(error: Option<&str>) -> RepositoryFetchStatus {
        RepositoryFetchStatus {
            checked_at: test_date(),
            ok_at: None,
            failed: true,
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn failed_fetch_fails_the_repository_step_with_its_error() {
        let fetch = failed_fetch(Some("Name or service not known"));
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                fetch: Some(&fetch),
                ..input(GITEA_REPOSITORY, None, &[])
            },
        );
        assert_eq!(chain.repository.state, Failing);
        assert_eq!(
            chain.repository.detail,
            "Repository fetch failed: Name or service not known"
        );
        assert_eq!(chain.repository.at, Some(test_date()));
        assert_eq!(
            chain.repository.action,
            Some(TaskGitHostChainStepAction::EditRepositoryUrl)
        );
    }

    #[test]
    fn failed_fetch_with_hidden_error_names_repository_and_host() {
        let fetch = failed_fetch(None);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                fetch: Some(&fetch),
                ..input(GITEA_REPOSITORY, None, &[])
            },
        );
        assert_eq!(
            chain.repository.detail,
            "Cannot fetch acme/app from git.example.com"
        );
    }

    #[test]
    fn successful_fetch_keeps_the_repository_step_ok() {
        let fetch = RepositoryFetchStatus {
            ok_at: Some(test_date()),
            failed: false,
            ..failed_fetch(None)
        };
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                fetch: Some(&fetch),
                ..input(GITEA_REPOSITORY, None, &[])
            },
        );
        assert_eq!(chain.repository.state, Ok);
    }

    #[test]
    fn delivery_that_matched_no_task_needs_attention_with_its_reason() {
        let selected = connection(true);
        let newest = IncomingWebhookDeliveryResponse {
            result: DeliveryResult::NoMatchingTask,
            detail: Some("app has no trigger for push events".to_owned()),
            queued: 0,
            ..delivery()
        };
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
            &TaskRepositoryStatusCheckInput {
                newest_delivery: Some(&newest),
                ..input(GITEA_REPOSITORY, Some(&selected), &[])
            },
        );
        assert_eq!(chain.incoming_events.state, Attention);
        assert_eq!(
            chain.incoming_events.detail,
            "push event matched no task: app has no trigger for push events"
        );
        assert_eq!(chain.incoming_events.action, None);
    }

    #[test]
    fn delivery_without_a_trigger_for_its_event_offers_to_add_one() {
        let selected = connection(true);
        let newest = IncomingWebhookDeliveryResponse {
            result: DeliveryResult::NoMatchingTask,
            queued: 0,
            ..delivery()
        };
        let missing = TaskRepositoryStatusCheckInput {
            newest_delivery: Some(&newest),
            missing_trigger_type: Some(TriggerType::ReporterPush),
            ..input(GITEA_REPOSITORY, Some(&selected), &[])
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&missing)
                .incoming_events
                .action,
            Some(TaskGitHostChainStepAction::AddTrigger {
                trigger_type: TriggerType::ReporterPush
            })
        );
        let view_only = TaskRepositoryStatusCheckInput {
            can_edit_task: false,
            ..missing
        };
        assert_eq!(
            check_task_repository_readable_git_host_webhook_and_commit_status(&view_only)
                .incoming_events
                .action,
            None
        );
    }

    #[test]
    fn view_only_caller_gets_no_edit_actions() {
        fn view_only<'a>(
            repository: &'a str,
            connection: Option<&'a GitHostConnectionSummary>,
            available: &'a [GitHostConnectionSummary],
        ) -> TaskRepositoryStatusCheckInput<'a> {
            TaskRepositoryStatusCheckInput {
                can_edit_task: false,
                can_manage_integrations: false,
                can_create_connection: false,
                report_status: false,
                can_install_github_app: false,
                ..input(repository, connection, available)
            }
        }
        let available = [connection(true)];
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&view_only(
            "not a url",
            None,
            &available,
        ));
        assert_eq!(chain.repository.action, None);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&view_only(
            GITEA_REPOSITORY,
            None,
            &available,
        ));
        assert_eq!(chain.connection.action, None);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&view_only(
            "github:acme/app",
            None,
            &[],
        ));
        assert_eq!(chain.connection.action, None);
        let selected = connection(true);
        let chain = check_task_repository_readable_git_host_webhook_and_commit_status(&view_only(
            GITEA_REPOSITORY,
            Some(&selected),
            &[],
        ));
        assert_eq!(chain.commit_status.action, None);
        assert_eq!(
            chain.incoming_events.action,
            Some(TaskGitHostChainStepAction::AddWebhookOnHost {
                webhook_url: "https://ci.example.com/api/v1/hooks/gitea/gitea".to_owned()
            })
        );
    }
}
