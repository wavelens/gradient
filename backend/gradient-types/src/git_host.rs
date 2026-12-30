/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::input::redact_credentials;
use crate::repository_address::AddressParts;
pub use gradient_api_types::{AutoAddedTaskDefaults, GitHostConnectionOwner};
pub use gradient_entity::git_host_connection::GitHostType;

pub const MIN_WEBHOOK_SECRET_LENGTH: usize = 16;

pub struct GitHostConnectionCapabilities {
    pub github_app: bool,
    pub receives_events: bool,
    pub reports_status: bool,
    pub has_base_url: bool,
    pub has_access_token: bool,
    pub has_webhook_secret: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingGitHostConnectionSetting {
    Capability,
    BaseUrlOrAccessTokenForStatus,
    WebhookSecretForEvents,
}

#[derive(Debug, thiserror::Error)]
pub enum AutoAddedTaskDefaultsCheckError {
    #[error("Invalid wildcard for the task that Gradient added to a new repository: {0}")]
    InvalidWildcard(#[from] crate::input::InputError),
    #[error("Gradient can add tasks to a new repository only with at least one trigger.")]
    NoTrigger,
    #[error(
        "The `post_request` trigger type must have a secret. Gradient can add tasks for new repositories, but those tasks can't use this trigger type."
    )]
    PostRequestTrigger,
    #[error("Invalid trigger for the task that Gradient can add for a new repository: {0}")]
    InvalidTrigger(#[from] crate::triggers::TriggerConfigError),
}

pub fn check_auto_added_task_defaults(
    defaults: AutoAddedTaskDefaults,
) -> Result<AutoAddedTaskDefaults, AutoAddedTaskDefaultsCheckError> {
    defaults
        .wildcard
        .join(",")
        .parse::<crate::wildcard::Wildcard>()?;
    if defaults.triggers.is_empty() {
        return Err(AutoAddedTaskDefaultsCheckError::NoTrigger);
    }
    let triggers = defaults
        .triggers
        .into_iter()
        .map(|trigger| {
            if trigger.trigger_type() == crate::triggers::TriggerType::PostRequest {
                return Err(AutoAddedTaskDefaultsCheckError::PostRequestTrigger);
            }
            trigger.validate_path_filter_pattern_limits()?;
            Ok(trigger.validate_and_convert_cron_to_six_fields()?)
        })
        .collect::<Result<_, _>>()?;
    Ok(AutoAddedTaskDefaults {
        triggers,
        ..defaults
    })
}

impl GitHostConnectionCapabilities {
    pub fn check(&self) -> Result<(), MissingGitHostConnectionSetting> {
        if !self.receives_events && !self.reports_status {
            return Err(MissingGitHostConnectionSetting::Capability);
        }
        if !self.github_app && self.reports_status && !(self.has_base_url && self.has_access_token)
        {
            return Err(MissingGitHostConnectionSetting::BaseUrlOrAccessTokenForStatus);
        }
        if !self.github_app && self.receives_events && !self.has_webhook_secret {
            return Err(MissingGitHostConnectionSetting::WebhookSecretForEvents);
        }
        Ok(())
    }
}

pub fn url_host(url: &str) -> Option<String> {
    let s = url.trim();
    AddressParts::parse_address(s)
        .ok()
        .map(|address| address.host.to_ascii_lowercase())
}

pub fn repository_host(repository: &str) -> Option<String> {
    let lower = repository.trim().to_ascii_lowercase();
    let lower = lower.strip_prefix("git+").unwrap_or(&lower);
    if lower.starts_with("github:") {
        Some("github.com".to_owned())
    } else if lower.starts_with("gitlab:") {
        Some("gitlab.com".to_owned())
    } else {
        url_host(repository).map(|host| match host.as_str() {
            "ssh.github.com" => "github.com".to_owned(),
            _ => host,
        })
    }
}

pub fn host_name_of_git_host_type_and_base_url(
    git_host_type: GitHostType,
    base_url: Option<&str>,
) -> Option<String> {
    match (base_url, git_host_type) {
        (Some(base_url), _) => url_host(base_url),
        (None, GitHostType::GitHub) => Some("github.com".to_owned()),
        (None, GitHostType::GitLab) => Some("gitlab.com".to_owned()),
        (None, GitHostType::Gitea | GitHostType::Forgejo) => None,
    }
}

pub fn check_task_repository_url_host_matches_git_host_connection_host(
    repository: &str,
    git_host_type: GitHostType,
    base_url: Option<&str>,
    allowed_repository_hosts: &[String],
) -> Result<(), String> {
    let host = repository_host(repository)
        .ok_or_else(|| format!("Can't read the host of {repository}"))?;
    let expected = host_name_of_git_host_type_and_base_url(git_host_type, base_url)
        .ok_or_else(|| "The connection has no base URL".to_owned())?;
    if expected != host
        && !allowed_repository_hosts
            .iter()
            .any(|allowed| allowed.trim().eq_ignore_ascii_case(&host))
    {
        return Err(format!(
            "Repository host {host} is neither the connection host {expected} nor one of the connection's allowed repository hosts"
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0} is not a host name. Enter a host name such as ssh.example.com, without a scheme, user, port or path."
)]
pub struct InvalidAllowedRepositoryHost(pub String);

pub fn normalize_allowed_repository_hosts(
    hosts: Vec<String>,
) -> Result<Vec<String>, InvalidAllowedRepositoryHost> {
    let mut normalized = hosts
        .into_iter()
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .map(|host| {
            if is_host_name(&host) {
                Ok(host)
            } else {
                Err(InvalidAllowedRepositoryHost(host))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

fn is_host_name(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

pub fn base_url_of_git_host_type_and_base_url(
    git_host_type: GitHostType,
    base_url: Option<&str>,
) -> Option<&str> {
    match (base_url, git_host_type) {
        (Some(base_url), _) => Some(base_url),
        (None, GitHostType::GitLab) => Some("https://gitlab.com"),
        (None, GitHostType::GitHub | GitHostType::Gitea | GitHostType::Forgejo) => None,
    }
}

pub fn base_url_of_git_host_connection(connection: &crate::MGitHostConnection) -> Option<&str> {
    base_url_of_git_host_type_and_base_url(connection.git_host_type, connection.base_url.as_deref())
}

pub fn stored_host_differs(
    current: &crate::MGitHostConnection,
    git_host_type: GitHostType,
    base_url: Option<&str>,
) -> bool {
    current.git_host_type != git_host_type
        || match (base_url, current.base_url.as_deref()) {
            (Some(next), Some(current)) => {
                gradient_util::http_base_url::urls_differ_in_scheme_host_or_port(next, current)
            }
            (next, current) => next.is_some() != current.is_some(),
        }
}

pub fn host_name_of_git_host_connection(connection: &crate::MGitHostConnection) -> Option<String> {
    host_name_of_git_host_type_and_base_url(
        connection.git_host_type,
        connection.base_url.as_deref(),
    )
}

pub fn check_task_repository_url_can_use_git_host_connection(
    repository: &str,
    connection: &crate::MGitHostConnection,
) -> Result<(), String> {
    check_task_repository_url_host_matches_git_host_connection_host(
        repository,
        connection.git_host_type,
        connection.base_url.as_deref(),
        &connection.allowed_repository_hosts,
    )?;
    if crate::flake_url::parse_owner_repo(repository).is_none() {
        return Err(format!(
            "Can't read owner and repository from {}",
            redact_credentials(repository)
        ));
    }
    Ok(())
}

pub fn shared_parent_domain_host(
    repository: &str,
    connection: &crate::MGitHostConnection,
) -> Option<String> {
    fn domain(host: &str) -> &str {
        match host.split_once('.') {
            Some((_, parent)) if parent.contains('.') => parent,
            _ => host,
        }
    }
    let is_domain_name = |host: &str| {
        is_host_name(host)
            && host
                .rsplit('.')
                .next()
                .is_some_and(|top| !top.chars().all(|c| c.is_ascii_digit()))
    };
    if connection.github_installation_id.is_some()
        || !crate::input::check_repository_url_is_ssh(repository)
        || check_task_repository_url_can_use_git_host_connection(repository, connection).is_ok()
        || crate::flake_url::parse_owner_repo(repository).is_none()
    {
        return None;
    }
    let host = repository_host(repository)?;
    let expected = host_name_of_git_host_connection(connection)?;
    (is_domain_name(&host) && is_domain_name(&expected) && domain(&host) == domain(&expected))
        .then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MGitHostConnection;

    #[test]
    fn a_github_app_installation_needs_no_credentials() {
        let installation = GitHostConnectionCapabilities {
            github_app: true,
            receives_events: true,
            reports_status: true,
            has_base_url: false,
            has_access_token: false,
            has_webhook_secret: false,
        };
        assert_eq!(installation.check(), Ok(()));
        let token_without_url = GitHostConnectionCapabilities {
            github_app: false,
            receives_events: false,
            has_access_token: true,
            ..installation
        };
        assert_eq!(
            token_without_url.check(),
            Err(MissingGitHostConnectionSetting::BaseUrlOrAccessTokenForStatus)
        );
    }

    fn connection(git_host_type: GitHostType, base_url: Option<&str>) -> MGitHostConnection {
        MGitHostConnection {
            git_host_type,
            base_url: base_url.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn a_repository_on_the_connection_host_fits() {
        let gitea = connection(GitHostType::Gitea, Some("https://git.example.com"));
        for repo in [
            "https://git.example.com/acme/infra",
            "git@git.example.com:acme/infra.git",
            "git+https://git.example.com/acme/infra?dir=nix",
        ] {
            assert_eq!(
                check_task_repository_url_can_use_git_host_connection(repo, &gitea),
                Ok(()),
                "{repo}"
            );
        }
        let github = connection(GitHostType::GitHub, None);
        assert_eq!(
            check_task_repository_url_can_use_git_host_connection("github:acme/infra", &github),
            Ok(())
        );
    }

    #[test]
    fn a_repository_on_another_host_is_refused_with_both_hosts() {
        let github = connection(GitHostType::GitHub, None);
        let reason = check_task_repository_url_can_use_git_host_connection(
            "https://gitlab.com/a/b",
            &github,
        )
        .unwrap_err();
        assert!(
            reason.contains("gitlab.com") && reason.contains("github.com"),
            "{reason}"
        );
    }

    #[test]
    fn an_unreadable_repository_url_is_reported_without_its_login() {
        let reason = check_task_repository_url_can_use_git_host_connection(
            "https://user:hunter2@github.com/acme",
            &connection(GitHostType::GitHub, None),
        )
        .unwrap_err();

        assert!(reason.contains("github.com/acme"), "{reason}");
        assert!(!reason.contains("hunter2"), "{reason}");
    }

    #[test]
    fn a_github_repository_over_ssh_on_port_443_fits_a_github_connection() {
        assert_eq!(
            check_task_repository_url_can_use_git_host_connection(
                "git+ssh://git@ssh.github.com:443/example/repo.git",
                &connection(GitHostType::GitHub, None),
            ),
            Ok(())
        );
    }

    #[test]
    fn only_a_sibling_host_of_the_connection_host_is_suggested_to_allow() {
        let gitea = connection(GitHostType::Gitea, Some("https://git.example.com"));
        assert_eq!(
            shared_parent_domain_host("ssh://git@ssh.example.com:2222/acme/infra.git", &gitea)
                .as_deref(),
            Some("ssh.example.com")
        );
        assert_eq!(
            shared_parent_domain_host("git@example.com:acme/infra.git", &gitea).as_deref(),
            Some("example.com")
        );
        for repo in [
            "https://git.example.com/acme/infra",
            "https://gitlab.example.com/acme/infra",
            "ssh://git@git.other.org/acme/infra.git",
            "ssh://git@a.b.example.com/acme/infra.git",
            "ssh://git@ssh.example.com",
        ] {
            assert_eq!(shared_parent_domain_host(repo, &gitea), None, "{repo}");
        }
        let by_address = connection(GitHostType::Gitea, Some("https://10.0.0.1"));
        assert_eq!(
            shared_parent_domain_host("ssh://git@11.0.0.1/acme/infra.git", &by_address),
            None
        );
        let installation = MGitHostConnection {
            github_installation_id: Some(1),
            ..connection(GitHostType::GitHub, Some("https://github.example.com"))
        };
        assert_eq!(
            shared_parent_domain_host("ssh://git@ssh.example.com/acme/infra.git", &installation),
            None
        );
    }

    #[test]
    fn a_repository_on_an_allowed_repository_host_fits() {
        let gitea = MGitHostConnection {
            allowed_repository_hosts: vec!["ssh.example.com".to_owned()],
            ..connection(GitHostType::Gitea, Some("https://git.example.com"))
        };
        for repo in [
            "ssh://git@ssh.example.com:2222/acme/infra.git",
            "https://git.example.com/acme/infra",
        ] {
            assert_eq!(
                check_task_repository_url_can_use_git_host_connection(repo, &gitea),
                Ok(()),
                "{repo}"
            );
        }
        assert!(
            check_task_repository_url_can_use_git_host_connection(
                "ssh://git@other.example.com/acme/infra.git",
                &gitea
            )
            .is_err()
        );
    }

    #[test]
    fn allowed_repository_hosts_are_bare_lowercase_host_names() {
        assert_eq!(
            normalize_allowed_repository_hosts(vec![
                " SSH.example.com ".to_owned(),
                "ssh.example.com".to_owned(),
                String::new(),
                "a-b.example".to_owned(),
            ]),
            Ok(vec!["a-b.example".to_owned(), "ssh.example.com".to_owned()])
        );
        for invalid in [
            "ssh://ssh.example.com",
            "git@ssh.example.com",
            "ssh.example.com:2222",
            "ssh.example.com/acme",
            "-ssh.example.com",
            "ssh..example.com",
        ] {
            assert_eq!(
                normalize_allowed_repository_hosts(vec![invalid.to_owned()]),
                Err(InvalidAllowedRepositoryHost(invalid.to_owned())),
                "{invalid}"
            );
        }
    }

    #[test]
    fn a_connection_without_base_url_fits_only_repositories_on_its_service_default_host() {
        let legacy_gitlab = connection(GitHostType::GitLab, None);
        for repo in ["https://gitlab.com/acme/infra", "gitlab:acme/infra"] {
            assert_eq!(
                check_task_repository_url_can_use_git_host_connection(repo, &legacy_gitlab),
                Ok(()),
                "{repo}"
            );
        }
        assert!(
            check_task_repository_url_can_use_git_host_connection(
                "https://gitlab.example.com/acme/infra",
                &legacy_gitlab
            )
            .is_err()
        );
        let legacy_gitea = connection(GitHostType::Gitea, None);
        assert!(
            check_task_repository_url_can_use_git_host_connection(
                "https://gitea.example.com/acme/infra",
                &legacy_gitea
            )
            .is_err()
        );
    }

    #[test]
    fn a_repository_without_owner_and_name_is_refused() {
        let gitea = connection(GitHostType::Gitea, Some("https://git.example.com"));
        let reason = check_task_repository_url_can_use_git_host_connection(
            "https://git.example.com",
            &gitea,
        )
        .unwrap_err();
        assert!(reason.contains("owner and repository"), "{reason}");
        assert!(
            check_task_repository_url_can_use_git_host_connection("not a url", &gitea).is_err()
        );
    }

    #[test]
    fn host_parsing_covers_url_shapes() {
        assert_eq!(
            url_host("https://github.com/foo/bar").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            url_host("git@gitea.example.com:foo/bar.git").as_deref(),
            Some("gitea.example.com")
        );
        assert_eq!(
            url_host("ssh://git@gitlab.com:2222/foo/bar").as_deref(),
            Some("gitlab.com")
        );
        assert_eq!(url_host("not a url"), None);
    }

    #[test]
    fn an_owner_reads_back_from_its_text_form() {
        for owner in [
            GitHostConnectionOwner::Instance,
            GitHostConnectionOwner::Team {
                name: "aliceteam".into(),
            },
            GitHostConnectionOwner::Project {
                name: "infra".into(),
            },
        ] {
            assert_eq!(
                owner.to_string().parse::<GitHostConnectionOwner>(),
                Ok(owner)
            );
        }
        assert!("team/".parse::<GitHostConnectionOwner>().is_err());
        assert!("cache/x".parse::<GitHostConnectionOwner>().is_err());
    }
}
