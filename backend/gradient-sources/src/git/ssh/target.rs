/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::repository_address::AddressParts;
use std::io;

const DEFAULT_USER: &str = "git";
const DEFAULT_PORT: u16 = 22;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SshTarget {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl SshTarget {
    pub fn parse(url: &str) -> io::Result<Self> {
        let address = AddressParts::parse_address(url)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        if address.path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed SSH URL",
            ));
        }
        Ok(Self {
            user: match address.scheme {
                Some(_) => address.user.unwrap_or(DEFAULT_USER).replace("%40", "@"),
                None => address.user.unwrap_or(DEFAULT_USER).to_owned(),
            },
            host: address.host.to_owned(),
            port: address.port.unwrap_or(DEFAULT_PORT),
            path: match address.scheme {
                Some(_) => format!("/{}", address.path),
                None => address.path.to_owned(),
            },
        })
    }

    pub fn command(&self, program: &str) -> String {
        let path = self.path.strip_prefix('/').filter(|p| p.starts_with('~'));
        let quoted = path
            .unwrap_or(&self.path)
            .replace('\'', r"'\''")
            .replace('!', r"'\!'");
        format!("{program} '{quoted}'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(user: &str, host: &str, port: u16, path: &str) -> SshTarget {
        SshTarget {
            user: user.to_owned(),
            host: host.to_owned(),
            port,
            path: path.to_owned(),
        }
    }

    #[test]
    fn ssh_url_with_user_and_port() {
        assert_eq!(
            SshTarget::parse("ssh://deploy@git.example.com:2222/org/repo.git").unwrap(),
            target("deploy", "git.example.com", 2222, "/org/repo.git")
        );
    }

    #[test]
    fn ssh_url_without_user_logs_in_as_git() {
        assert_eq!(
            SshTarget::parse("ssh://[::1]/srv/repo").unwrap(),
            target("git", "::1", 22, "/srv/repo")
        );
    }

    #[test]
    fn an_encoded_at_sign_in_the_user_is_decoded() {
        assert_eq!(
            SshTarget::parse("ssh://me%40corp.example@git.example:2222/r").unwrap(),
            target("me@corp.example", "git.example", 2222, "/r")
        );
    }

    #[test]
    fn scp_like_path_stays_relative() {
        assert_eq!(
            SshTarget::parse("git@github.com:org/repo.git").unwrap(),
            target("git", "github.com", 22, "org/repo.git")
        );
    }

    #[test]
    fn the_connection_goes_to_the_host_that_the_check_of_allowed_hosts_sees() {
        for url in [
            "git@allowed.example:o/r",
            "git@allowed.example:o@evil.example:r",
            "git@allowed.example:o/r@v1.git",
            "git@[::1]:o/r",
            "ssh://git:pw@allowed.example:2222/o/r",
            "ssh://git@evil.example@allowed.example/o/r",
            "ssh://git@[::1]:2222/o/r",
            "ssh://git@[::1]evil.example/o/r",
            "ssh://git@[allowed.example]/o/r",
            "ssh://git@allowed.example/o/r@evil.example:22/x",
        ] {
            let checked = url
                .parse::<gradient_types::RepositoryUrl>()
                .ok()
                .map(|url| {
                    (
                        url.git_server_host_name().to_owned(),
                        url.git_server_port().unwrap_or(DEFAULT_PORT),
                    )
                });
            let connected = SshTarget::parse(url)
                .ok()
                .map(|target| (target.host, target.port));
            assert_eq!(checked, connected, "{url}");
        }
    }

    #[test]
    fn url_without_path_is_rejected() {
        assert!(SshTarget::parse("ssh://github.com").is_err());
        assert!(SshTarget::parse("github.com:").is_err());
    }

    #[test]
    fn command_quotes_the_path_for_the_remote_shell() {
        let repo = target("git", "h", 22, "/it's here!");
        assert_eq!(
            repo.command("git-upload-pack"),
            r"git-upload-pack '/it'\''s here'\!''"
        );
    }

    #[test]
    fn command_drops_the_slash_before_a_home_directory() {
        let repo = target("git", "h", 22, "/~alice/repo");
        assert_eq!(
            repo.command("git-upload-pack"),
            "git-upload-pack '~alice/repo'"
        );
    }
}
