/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The SSH client itself can refuse every host and repository outside the project list. That
//! includes addresses that only Nix or Git know about, such as submodules of flake inputs.

use super::input_fetch::quote_for_posix_shell;
use gradient_types::{repository_address::AddressParts, strip_git_suffix};
use gradient_wire::types::CredentialScope;
use std::fmt::Write;
use std::path::Path;

const FORBIDDEN_PATH_CHARS: &[char] = &['"', '\'', '\\', ',', '*', '?', '!'];
const REPOSITORY_PATH_PREFIXES: [&str; 3] = ["", "/", "//"];
const REPOSITORY_PATH_ENDINGS: [&str; 4] = ["", "/", ".git", ".git/"];

struct SshRepositoryLocation {
    host: String,
    port: u16,
    path: String,
}

impl SshRepositoryLocation {
    fn parse(location: &str) -> Option<Self> {
        let address = format!("ssh://{location}");
        let address = AddressParts::parse_address(&address).ok()?;
        (address.user.is_none() && address.host.is_ascii()).then(|| Self {
            host: address.host.to_ascii_lowercase(),
            port: address.port_or_default(),
            path: address.path.trim_end_matches('/').to_owned(),
        })
    }

    // OpenSSH can tell upper and lower case apart inside the command. The first pattern list must cover
    // every character that isn't a letter. One extra list per letter can accept both its upper and lower
    // case.
    fn read_command_conditions(&self) -> Vec<String> {
        let path = self.path.as_str();
        if path.is_empty()
            || path.contains(|c: char| c.is_control() || FORBIDDEN_PATH_CHARS.contains(&c))
        {
            return Vec::new();
        }
        let any_letters = replace_ascii_letters_with_wildcard(path);
        REPOSITORY_PATH_PREFIXES
            .iter()
            .map(|start| (start, split_command_around_repo_path(start, path)))
            .filter(|(_, commands)| !commands.is_empty())
            .map(|(start, commands)| {
                let commands_with_any_letters: Vec<String> = commands
                    .iter()
                    .flat_map(|(before, after)| {
                        REPOSITORY_PATH_ENDINGS
                            .iter()
                            .filter(|end| {
                                end.starts_with(".git") || strip_git_suffix(path).is_none()
                            })
                            .map(|end| format!("{before}{start}{any_letters}{end}{after}"))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let one_list_per_letter = path
                    .char_indices()
                    .filter(|(_, c)| c.is_ascii_alphabetic())
                    .map(|(index, letter)| {
                        let earlier = &any_letters[..index];
                        let both_cases: Vec<String> = commands
                            .iter()
                            .flat_map(|(before, _)| {
                                [letter.to_ascii_lowercase(), letter.to_ascii_uppercase()]
                                    .map(|letter| format!("{before}{start}{earlier}{letter}*"))
                            })
                            .collect();
                        both_cases.join(",")
                    });
                std::iter::once(commands_with_any_letters.join(","))
                    .chain(one_list_per_letter)
                    .map(|patterns| format!(" command \"{patterns}\""))
                    .collect()
            })
            .collect()
    }
}

fn replace_ascii_letters_with_wildcard(text: &str) -> String {
    text.replace(|c: char| c.is_ascii_alphabetic(), "?")
}

fn split_command_around_repo_path(start: &str, path: &str) -> Vec<(&'static str, &'static str)> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "@%_-+=:./".contains(c);
    let is_in_home_directory = path.starts_with('~');
    let mut commands = Vec::new();
    if start.is_empty() || !is_in_home_directory {
        commands.push(("git-upload-pack '", "'"));
        commands.push(match path.chars().all(is_plain) {
            true => ("hg -R ", " serve --stdio"),
            false => ("hg -R '", "' serve --stdio"),
        });
    }
    if path.chars().all(|c| c == '~' || is_plain(c)) && (start == "/" || !is_in_home_directory) {
        commands.push(("git-lfs-authenticate ", " download"));
    }
    commands
}

pub(super) fn ssh_config_text(
    scope: &CredentialScope,
    private_key: &Path,
    refused_file: &Path,
) -> String {
    let hosts: Vec<SshRepositoryLocation> = scope
        .hosts
        .iter()
        .filter_map(|host| SshRepositoryLocation::parse(host))
        .filter(|location| location.path.is_empty())
        .collect();
    let repositories: Vec<SshRepositoryLocation> = scope
        .repositories
        .iter()
        .filter_map(|repository| SshRepositoryLocation::parse(repository))
        .filter(|repository| {
            !hosts
                .iter()
                .any(|host| (&host.host, host.port) == (&repository.host, repository.port))
        })
        .collect();

    let private_key = private_key.display().to_string().replace('%', "%%");
    let refused_file = quote_for_posix_shell(&refused_file.to_string_lossy()).replace('%', "%%");
    let mut text = String::new();
    let allowed = repositories
        .iter()
        .flat_map(|repository| {
            let conditions = repository.read_command_conditions();
            conditions
                .into_iter()
                .map(move |condition| (repository, condition))
        })
        .chain(hosts.iter().map(|host| (host, String::new())));
    for (SshRepositoryLocation { host, port, .. }, command) in allowed {
        let _ = writeln!(
            text,
            "Match host \"{host}\"{command} exec \"test %p = {port}\"\n  IdentityFile \"{private_key}\"\n  ProxyCommand none"
        );
    }
    // ssh executed this command as `exec 2> file`. The shell created an empty file and exited.
    // The connection failed.
    let _ = writeln!(
        text,
        "Match all\n  IdentityFile none\n  ProxyCommand 2> {refused_file}"
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "/project/key";
    const REFUSED: &str = "/project/it's refused %h";

    fn scope(hosts: &[&str], repositories: &[&str]) -> CredentialScope {
        let owned = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        CredentialScope {
            hosts: owned(hosts),
            repositories: owned(repositories),
        }
    }

    fn config(scope: &CredentialScope) -> String {
        ssh_config_text(scope, Path::new(KEY), Path::new(REFUSED))
    }

    fn ssh_offers_the_key(scope: &CredentialScope, arguments: &[&str]) -> bool {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("ssh_config");
        std::fs::write(&file, config(scope)).unwrap();
        let output = std::process::Command::new("ssh")
            .arg("-F")
            .arg(&file)
            .arg("-G")
            .args(arguments)
            .env("SHELL", "/bin/sh")
            .output()
            .expect("start ssh from PATH");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        let settings = String::from_utf8(output.stdout).unwrap();
        let has = |line: &str| settings.lines().any(|setting| setting == line);
        let offers_key = has(&format!("identityfile {KEY}"));
        let is_refused = settings.lines().any(|l| l.starts_with("proxycommand 2>"));
        assert_ne!(offers_key, is_refused, "{arguments:?}: {settings}");
        offers_key
    }

    #[test]
    fn ssh_offers_the_key_only_to_an_allowed_host_and_port() {
        let scope = scope(&["allowed.example", "other-port.example:2222"], &[]);
        for (arguments, expected) in [
            (&["git@allowed.example"][..], true),
            (&["ALLOWED.example"], true),
            (&["-p", "2222", "other-port.example"], true),
            (&["-p", "2222", "allowed.example"], false),
            (&["other-port.example"], false),
            (&["evil.example"], false),
            (&["sub.allowed.example"], false),
            (&["allowed.example.evil.example"], false),
            (&["git@allowed.example/o@evil.example"], false),
            (&["git@allowed.example@evil.example"], false),
            (&["allowed.example."], false),
        ] {
            assert_eq!(
                ssh_offers_the_key(&scope, arguments),
                expected,
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn ssh_offers_the_key_for_a_single_repository_only_with_its_read_commands() {
        let scope = scope(&[], &["one.example/Org/repo", "[2001:db8::1]:23/srv/r"]);
        for (host, port, command, expected) in [
            ("one.example", "22", "git-upload-pack 'Org/repo.git'", true),
            ("one.example", "22", "git-upload-pack '/Org/repo'", true),
            (
                "one.example",
                "22",
                "git-lfs-authenticate /Org/repo.git download",
                true,
            ),
            ("one.example", "22", "hg -R Org/repo serve --stdio", true),
            ("2001:db8::1", "23", "git-upload-pack '/srv/r'", true),
            ("2001:db8::1", "22", "git-upload-pack '/srv/r'", false),
            ("one.example", "22", "git-upload-pack 'Org/repo2'", false),
            ("one.example", "22", "git-upload-pack 'Org/other'", false),
            ("one.example", "22", "git-receive-pack 'Org/repo'", false),
            ("one.example", "22", "", false),
            ("evil.example", "22", "git-upload-pack 'Org/repo'", false),
        ] {
            let mut arguments = vec!["-p", port, host];
            arguments.extend(Some(command).filter(|command| !command.is_empty()));
            assert_eq!(
                ssh_offers_the_key(&scope, &arguments),
                expected,
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn letters_match_in_both_cases_and_only_at_their_own_position() {
        let scope = scope(&[], &["a.example/aab"]);
        let letters = ["a", "b", "A", "/"];
        for start in ["", "/"] {
            for (first, second, third) in letters
                .iter()
                .flat_map(|first| letters.iter().map(move |second| (first, second)))
                .flat_map(|(first, second)| letters.map(|third| (first, second, third)))
            {
                let path = format!("{start}{first}{second}{third}");
                let expected = path.trim_start_matches('/').eq_ignore_ascii_case("aab");
                let command = format!("git-upload-pack '{path}'");
                assert_eq!(
                    ssh_offers_the_key(&scope, &["a.example", &command]),
                    expected,
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn a_name_that_ends_in_git_needs_the_git_ending() {
        for name in ["r.git", "r.GIT"] {
            let scope = scope(&[], &[&format!("a.example/o/{name}")]);
            for (command, expected) in [
                ("git-upload-pack '/o/r.git.git'", true),
                ("git-upload-pack 'o/R.git.git/'", true),
                ("git-lfs-authenticate /o/r.git.git download", true),
                ("git-upload-pack '/o/r.git'", false),
                ("git-upload-pack '/o/r'", false),
                ("git-lfs-authenticate /o/r download", false),
            ] {
                assert_eq!(
                    ssh_offers_the_key(&scope, &["a.example", command]),
                    expected,
                    "{name}: {command}"
                );
            }
        }
    }

    #[test]
    fn the_git_folder_of_a_checkout_is_allowed_only_itself() {
        for url in ["ssh://git@a.example/o/r/.git", "git@a.example:o/r/.git/"] {
            let repository = gradient_types::repository_url_host_port_path(url).unwrap();
            let scope = scope(&[], &[&repository]);
            for (command, expected) in [
                ("git-upload-pack '/o/r/.git'", true),
                ("git-upload-pack 'o/r/.git/'", true),
                ("git-lfs-authenticate /o/r/.git download", true),
                ("git-upload-pack '/o/r'", false),
                ("git-upload-pack '/o/r.git'", false),
            ] {
                assert_eq!(
                    ssh_offers_the_key(&scope, &["a.example", command]),
                    expected,
                    "{url}: {command}"
                );
            }
        }
    }

    #[test]
    fn a_path_with_special_characters_is_allowed_only_in_quotes() {
        let scope = scope(&[], &["a.example/o/r download;id", "a.example/~u/r"]);
        for (command, expected) in [
            ("git-upload-pack '/o/r download;id.git'", true),
            ("hg -R 'o/r download;id' serve --stdio", true),
            ("hg -R o/r download;id serve --stdio", false),
            ("git-lfs-authenticate /o/r download;id download", false),
            ("git-lfs-authenticate /o/r download", false),
            ("git-upload-pack '~u/r'", true),
            ("hg -R '~u/r' serve --stdio", true),
            ("git-lfs-authenticate /~u/r download", true),
            ("git-lfs-authenticate ~u/r download", false),
            ("git-upload-pack '/~u/r'", false),
            ("git-upload-pack '//~u/r'", false),
        ] {
            assert_eq!(
                ssh_offers_the_key(&scope, &["a.example", command]),
                expected,
                "{command}"
            );
        }
    }

    #[test]
    fn an_entry_cannot_add_a_setting_or_a_wildcard() {
        let refused_only = config(&CredentialScope::default());
        let hosts = [
            "*",
            "?.example",
            "a.example,*",
            "!a.example",
            "a.example\nHost *",
            "a.example\"",
            "a.example exec",
            "user@a.example",
            "a.example/path",
            "a.example?",
            "%h",
            "",
        ];
        let repositories = [
            "a.example/",
            "a.example/*",
            "a.example/r,git-upload-pack *",
            "a.example/r\"\n  ProxyCommand none",
            "a.example/r'",
            "a.example/r\\",
            "a.example/r\rHost *",
            "*/o/r",
        ];
        assert_eq!(config(&scope(&hosts, &repositories)), refused_only);
        assert_eq!(
            refused_only,
            "Match all\n  IdentityFile none\n  ProxyCommand 2> '/project/it'\\''s refused %%h'\n"
        );
    }

    #[test]
    fn a_repository_on_an_allowed_host_needs_no_limit_by_command() {
        let with_repository = scope(&["a.example"], &["a.example/o/r"]);
        assert_eq!(
            config(&with_repository),
            config(&scope(&["a.example"], &[]))
        );
    }
}
