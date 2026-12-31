/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! `XDG_CONFIG_HOME` must locate the config file on every platform (#536). The native macOS
//! strategy is resolving to `~/Library/Application Support` and ignoring it.

use assert_cmd::Command;
use std::fs;
use tempfile::TempDir;

#[test]
fn config_is_written_below_xdg_config_home() {
    let home = TempDir::new().unwrap();

    Command::cargo_bin("gradient")
        .unwrap()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args(["config", "server", "http://example.invalid"])
        .assert()
        .success();

    let config = home.path().join("gradient").join("accounts.toml");
    let contents = fs::read_to_string(&config).expect("accounts.toml below XDG_CONFIG_HOME");
    assert!(
        contents.contains("http://example.invalid"),
        "server not persisted: {contents}"
    );
}

#[test]
fn config_is_read_back_from_xdg_config_home() {
    let home = TempDir::new().unwrap();
    let dir = home.path().join("gradient");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.toml"),
        "Server = 'http://seeded.invalid'\n",
    )
    .unwrap();

    Command::cargo_bin("gradient")
        .unwrap()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args(["config", "server"])
        .assert()
        .success()
        .stdout(predicates::str::contains("http://seeded.invalid"));
}

#[cfg(unix)]
#[test]
fn a_command_ends_without_a_message_when_the_reader_of_its_output_is_gone() {
    use std::os::unix::process::ExitStatusExt as _;
    const SIGPIPE: i32 = 13;
    let home = TempDir::new().unwrap();
    let closed_pipe = || std::process::Stdio::from(std::io::pipe().unwrap().1);
    let closed_socket = || {
        let (socket, _) = std::os::unix::net::UnixStream::pair().unwrap();
        std::process::Stdio::from(std::os::fd::OwnedFd::from(socket))
    };

    for closed_output in [
        closed_pipe(),
        closed_socket(),
        closed_pipe(),
        closed_socket(),
    ]
    .into_iter()
    .zip([
        &["config", "server"][..],
        &["config", "server"],
        &["--json", "account", "list"],
        &["--json", "account", "list"],
    ]) {
        let (stdout, arguments) = closed_output;
        let ended = std::process::Command::new(assert_cmd::cargo::cargo_bin("gradient"))
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("GRADIENT_SERVER", "http://example.invalid")
            .args(arguments)
            .stdout(stdout)
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&ended.stderr), "", "{arguments:?}");
        assert_eq!(ended.status.signal(), Some(SIGPIPE), "{arguments:?}");
    }
}
