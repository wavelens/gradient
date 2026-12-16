/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use gradient_types::fetch_source_allowlist_and_request_validation::ValidatedFlakeLock;
use gradient_wire::types::{NixChannelInputPinned, NixChannelPin};
use serde_json::{Value, json};

use super::{ExistingNixFiles, applies, generate_flake_lock, generate_flake_nix};

const NIX_FEATURES: [&str; 2] = ["--extra-experimental-features", "nix-command flakes"];

fn make_existing_nix_files_from_names(names: &[&str]) -> ExistingNixFiles {
    let has = |file: &str| names.contains(&file);
    ExistingNixFiles {
        has_flake_nix: has("flake.nix"),
        has_default_nix: has("default.nix"),
        has_shell_nix: has("shell.nix"),
        has_release_nix: has("release.nix"),
    }
}

fn make_pinned_channel(name: &str, url: &str) -> NixChannelInputPinned {
    NixChannelInputPinned {
        name: name.into(),
        url: url.into(),
        pin: NixChannelPin {
            locked_url: format!("{url}?locked=1"),
            nar_hash: "sha256-ophg+3W6teOI3NxjdBZfSNoCyW93p+8dmtfHPCtMEs8=".into(),
            last_modified: 1_700_000_000,
        },
    }
}

#[test]
fn applies_only_without_flake_nix_and_with_a_default_shell_or_release_file() {
    let files = make_existing_nix_files_from_names;
    assert!(applies(&files(&["default.nix"])));
    assert!(applies(&files(&["shell.nix"])));
    assert!(applies(&files(&["release.nix"])));
    assert!(applies(&files(&["default.nix", "shell.nix"])));
    assert!(!applies(&files(&[
        "flake.nix",
        "default.nix",
        "release.nix"
    ])));
    assert!(!applies(&files(&[])));
}

#[test]
fn flake_nix_for_default_shell_and_release_matches_the_spec_template() {
    let channels = [make_pinned_channel(
        "nixpkgs",
        "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz",
    )];

    assert_eq!(
        generate_flake_nix(
            &channels,
            &make_existing_nix_files_from_names(&["default.nix", "shell.nix", "release.nix"])
        ),
        r#"{
  inputs."nixpkgs" = { type = "tarball"; url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz"; flake = false; };

  outputs = inputs:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      lookupPath = [
        { prefix = "nixpkgs"; path = inputs."nixpkgs".outPath; }
      ];
      scopeFor = system:
        let scope = {
          __nixPath = lookupPath;
          import = path: builtins.scopedImport scope path;
          builtins = builtins // { currentSystem = system; import = scope.import; };
        }; in scope;
      load = system: file:
        let value = builtins.scopedImport (scopeFor system) file;
        in if builtins.isFunction value
          then value (builtins.intersectAttrs (builtins.functionArgs value) { inherit system; supportedSystems = [ system ]; })
          else value;
      normalise = value:
        if builtins.isList value then
          builtins.listToAttrs (builtins.genList (index: { name = toString index; value = builtins.elemAt value index; }) (builtins.length value))
        else if builtins.isAttrs value && value.type or null == "derivation" then { default = value; }
        else value;
      perSystem = f: builtins.listToAttrs (map (system: { name = system; value = f system; }) systems);
    in {
      legacyPackages = perSystem (system: normalise (load system ./default.nix));
      hydraJobs = perSystem (system: normalise (load system ./release.nix));
      devShells = perSystem (system: { default = load system ./shell.nix; });
    };
}
"#
    );
}

#[test]
fn an_output_exists_only_when_its_file_exists() {
    let only_shell = generate_flake_nix(&[], &make_existing_nix_files_from_names(&["shell.nix"]));
    assert!(!only_shell.contains("legacyPackages"), "{only_shell}");
    assert!(!only_shell.contains("hydraJobs"), "{only_shell}");
    assert!(only_shell.contains("devShells = "), "{only_shell}");

    let only_default =
        generate_flake_nix(&[], &make_existing_nix_files_from_names(&["default.nix"]));
    assert!(only_default.contains("legacyPackages = "), "{only_default}");
    assert!(!only_default.contains("hydraJobs"), "{only_default}");
    assert!(!only_default.contains("devShells"), "{only_default}");

    let only_release =
        generate_flake_nix(&[], &make_existing_nix_files_from_names(&["release.nix"]));
    assert!(only_release.contains("hydraJobs = "), "{only_release}");
    assert!(!only_release.contains("legacyPackages"), "{only_release}");
    assert!(!only_release.contains("devShells"), "{only_release}");
}

#[test]
fn channel_names_and_urls_are_escaped_as_nix_strings() {
    let flake = generate_flake_nix(
        &[make_pinned_channel(
            "foo-bar",
            "https://example.com/a\"b${c}.tar.xz",
        )],
        &make_existing_nix_files_from_names(&["default.nix"]),
    );

    assert!(
        flake.contains(
            r#"  inputs."foo-bar" = { type = "tarball"; url = "https://example.com/a\"b\${c}.tar.xz"; flake = false; };"#
        ),
        "{flake}"
    );
    assert!(
        flake.contains(r#"{ prefix = "foo-bar"; path = inputs."foo-bar".outPath; }"#),
        "{flake}"
    );
}

#[test]
fn flake_lock_has_one_tarball_node_per_channel_and_passes_the_lock_allowlist() {
    let channels = [
        make_pinned_channel(
            "nixpkgs",
            "https://channels.example.com/nixos/nixexprs.tar.xz",
        ),
        make_pinned_channel("home-manager", "http://example.com/hm.tar.gz"),
    ];
    let lock = generate_flake_lock(&channels);

    assert_eq!(
        serde_json::from_str::<Value>(&lock).unwrap(),
        json!({
            "nodes": {
                "home-manager": {
                    "flake": false,
                    "locked": {
                        "lastModified": 1_700_000_000,
                        "narHash": "sha256-ophg+3W6teOI3NxjdBZfSNoCyW93p+8dmtfHPCtMEs8=",
                        "type": "tarball",
                        "url": "http://example.com/hm.tar.gz?locked=1",
                    },
                    "original": { "type": "tarball", "url": "http://example.com/hm.tar.gz" },
                },
                "nixpkgs": {
                    "flake": false,
                    "locked": {
                        "lastModified": 1_700_000_000,
                        "narHash": "sha256-ophg+3W6teOI3NxjdBZfSNoCyW93p+8dmtfHPCtMEs8=",
                        "type": "tarball",
                        "url": "https://channels.example.com/nixos/nixexprs.tar.xz?locked=1",
                    },
                    "original": {
                        "type": "tarball",
                        "url": "https://channels.example.com/nixos/nixexprs.tar.xz",
                    },
                },
                "root": { "inputs": { "home-manager": "home-manager", "nixpkgs": "nixpkgs" } },
            },
            "root": "root",
            "version": 7,
        })
    );
    assert!(lock.ends_with("}\n"));

    let validated = ValidatedFlakeLock::parse(lock.into_bytes(), None).unwrap();
    assert_eq!(
        validated
            .validated_fetch_tree_input_by_node_key("nixpkgs")
            .and_then(|input| input.url_to_fetch()),
        Some("https://channels.example.com/nixos/nixexprs.tar.xz?locked=1")
    );
    assert!(
        validated
            .validated_fetch_tree_input_by_node_key("home-manager")
            .is_some()
    );
}

#[test]
fn a_channel_named_root_gets_a_free_node_key() {
    let lock: Value = serde_json::from_str(&generate_flake_lock(&[
        make_pinned_channel("root", "https://example.com/r.tar.xz"),
        make_pinned_channel("root_2", "https://example.com/r2.tar.xz"),
    ]))
    .unwrap();

    assert_eq!(
        lock["nodes"]["root"]["inputs"],
        json!({ "root": "root_3", "root_2": "root_2" })
    );
    assert_eq!(
        lock["nodes"]["root_3"]["original"]["url"],
        "https://example.com/r.tar.xz"
    );
    assert!(ValidatedFlakeLock::parse(serde_json::to_vec(&lock).unwrap(), None).is_ok());
}

fn nix_is_usable() -> bool {
    Command::new("nix")
        .args(NIX_FEATURES)
        .args(["eval", "--expr", "1"])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn serve_file_over_http(bytes: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&bytes);
        }
    });
    format!("http://127.0.0.1:{port}/")
}

fn make_fixed_time_tarball(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut directory = tar::Header::new_gnu();
    directory.set_entry_type(tar::EntryType::Directory);
    directory.set_mode(0o755);
    directory.set_mtime(1_700_000_000);
    directory.set_size(0);
    builder
        .append_data(&mut directory, format!("{top}/"), std::io::empty())
        .unwrap();
    for (name, content) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_mtime(1_700_000_000);
        header.set_size(content.len() as u64);
        builder
            .append_data(&mut header, format!("{top}/{name}"), content.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn create_repo_dir_with_flake(
    root: &Path,
    name: &str,
    channels: &[NixChannelInputPinned],
    files: &[(&str, &str)],
) -> PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    for (file, content) in files {
        std::fs::write(repo.join(file), content).unwrap();
    }
    let names: Vec<&str> = files.iter().map(|(name, _)| *name).collect();
    std::fs::write(
        repo.join("flake.nix"),
        generate_flake_nix(channels, &make_existing_nix_files_from_names(&names)),
    )
    .unwrap();
    std::fs::write(repo.join("flake.lock"), generate_flake_lock(channels)).unwrap();
    repo
}

fn eval_flake_attr_json_restricted(
    repo: &Path,
    attr: &str,
    allowed_uri: &str,
    apply: Option<&str>,
) -> Result<Value, String> {
    let mut command = Command::new("nix");
    command.args(NIX_FEATURES).args([
        "eval",
        "--json",
        "--option",
        "pure-eval",
        "true",
        "--option",
        "restrict-eval",
        "true",
        "--option",
        "allowed-uris",
        allowed_uri,
        "--no-update-lock-file",
        "--no-write-lock-file",
    ]);
    if let Some(apply) = apply {
        command.args(["--apply", apply]);
    }
    let output = command
        .arg(format!("path:{}#{attr}", repo.display()))
        .output()
        .unwrap();
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(serde_json::from_slice(&output.stdout).unwrap())
}

#[test]
fn generated_flake_evaluates_with_nix_under_pure_and_restricted_evaluation() {
    if !nix_is_usable() {
        eprintln!("skipped: no usable nix binary");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let channel_files = [(
        "default.nix",
        "{ ... }: { value = \"from channel\"; system = builtins.currentSystem; }\n",
    )];
    let unpacked = dir.path().join("unpacked");
    std::fs::create_dir_all(&unpacked).unwrap();
    for (name, content) in channel_files {
        std::fs::write(unpacked.join(name), content).unwrap();
    }
    let nar_hash = Command::new("nix")
        .args(NIX_FEATURES)
        .args(["hash", "path"])
        .arg(&unpacked)
        .output()
        .unwrap();
    let nar_hash = String::from_utf8(nar_hash.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let server = serve_file_over_http(make_fixed_time_tarball("channel-1", &channel_files));
    let url = format!("{server}channel.tar.gz");
    let channels = [NixChannelInputPinned {
        name: "foo-bar".into(),
        url: url.clone(),
        pin: NixChannelPin {
            locked_url: url,
            nar_hash,
            last_modified: 1_700_000_000,
        },
    }];
    let eval = |repo: &Path, attr: &str, apply: Option<&str>| {
        eval_flake_attr_json_restricted(repo, attr, &server, apply)
            .unwrap_or_else(|error| panic!("{attr}: {error}"))
    };

    let attrs = create_repo_dir_with_flake(
        dir.path(),
        "attrs",
        &channels,
        &[
            (
                "default.nix",
                "{ }: { channel = import <foo-bar> { }; nested = import ./nested.nix; }\n",
            ),
            ("nested.nix", "builtins.currentSystem\n"),
            (
                "shell.nix",
                "derivation { name = \"shell\"; system = builtins.currentSystem; builder = \"/bin/sh\"; }\n",
            ),
        ],
    );
    assert_eq!(
        eval(&attrs, "legacyPackages.aarch64-linux", None),
        json!({
            "channel": { "system": "aarch64-linux", "value": "from channel" },
            "nested": "aarch64-linux",
        })
    );
    assert_eq!(
        eval(&attrs, "devShells.x86_64-darwin.default.system", None),
        json!("x86_64-darwin")
    );

    let only_shell = create_repo_dir_with_flake(
        dir.path(),
        "only-shell",
        &[],
        &[(
            "shell.nix",
            "derivation { name = \"shell\"; system = builtins.currentSystem; builder = \"/bin/sh\"; }\n",
        )],
    );
    assert_eq!(
        eval(&only_shell, "devShells.x86_64-linux.default.name", None),
        json!("shell")
    );
    assert!(eval_flake_attr_json_restricted(&only_shell, "legacyPackages", &server, None).is_err());

    let single = create_repo_dir_with_flake(
        dir.path(),
        "derivation",
        &[],
        &[(
            "default.nix",
            "derivation { name = \"d\"; system = builtins.currentSystem; builder = \"/bin/sh\"; }\n",
        )],
    );
    assert_eq!(
        eval(
            &single,
            "legacyPackages.x86_64-linux",
            Some("builtins.attrNames")
        ),
        json!(["default"])
    );
    assert_eq!(
        eval(
            &single,
            "legacyPackages.aarch64-darwin.default.system",
            None
        ),
        json!("aarch64-darwin")
    );

    let list = create_repo_dir_with_flake(
        dir.path(),
        "list",
        &[],
        &[("default.nix", "[ 1 \"two\" ]\n")],
    );
    assert_eq!(
        eval(&list, "legacyPackages.x86_64-linux", None),
        json!({ "0": 1, "1": "two" })
    );

    let release = create_repo_dir_with_flake(
        dir.path(),
        "release",
        &channels,
        &[
            (
                "release.nix",
                "{ channel ? <foo-bar>, supportedSystems ? [ \"x86_64-linux\" ] }:\n\
                 let lib = import ./release-lib.nix { inherit supportedSystems; }; in\n\
                 { hello = lib.forAll (system: \"hello-${system}\"); channel = (import channel { }).value; }\n",
            ),
            (
                "release-lib.nix",
                "{ supportedSystems }:\n\
                 { forAll = f: builtins.listToAttrs (map (s: { name = s; value = f s; }) supportedSystems); }\n",
            ),
        ],
    );
    assert_eq!(
        eval(&release, "hydraJobs.aarch64-linux", None),
        json!({
            "channel": "from channel",
            "hello": { "aarch64-linux": "hello-aarch64-linux" },
        })
    );

    let required_system = create_repo_dir_with_flake(
        dir.path(),
        "release-required-system",
        &[],
        &[("release.nix", "{ system }: { inherit system; }\n")],
    );
    assert_eq!(
        eval(&required_system, "hydraJobs.x86_64-darwin.system", None),
        json!("x86_64-darwin")
    );

    let missing = create_repo_dir_with_flake(
        dir.path(),
        "missing-channel",
        &[],
        &[("default.nix", "import <nixpkgs> { }\n")],
    );
    let error =
        eval_flake_attr_json_restricted(&missing, "legacyPackages.x86_64-linux", &server, None)
            .unwrap_err();
    assert!(error.contains("nixpkgs"), "{error}");
}

#[test]
fn escaped_channel_name_and_url_read_back_unchanged_in_nix() {
    if !nix_is_usable() {
        eprintln!("skipped: no usable nix binary");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = "https://example.com/a\"b${c}\\d.tar.xz";
    let flake = dir.path().join("flake.nix");
    std::fs::write(
        &flake,
        generate_flake_nix(
            &[make_pinned_channel("foo-bar", url)],
            &make_existing_nix_files_from_names(&["default.nix", "shell.nix"]),
        ),
    )
    .unwrap();

    let output = Command::new("nix")
        .args(NIX_FEATURES)
        .args(["eval", "--json", "--file"])
        .arg(&flake)
        .arg("inputs")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({ "foo-bar": { "flake": false, "type": "tarball", "url": url } })
    );
}
