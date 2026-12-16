/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! This module can write `flake.nix` and `flake.lock` to repositories that don't have `flake.nix`. The `default.nix` file is `legacyPackages.<system>`. The `release.nix` file is `hydraJobs.<system>`. The `shell.nix` file is `devShells.<system>.default`. All files go through `builtins.scopedImport`. Lookups for `<name>` resolve to the project's Nix channels (locked tarball inputs of the flake). `builtins.currentSystem` is present on each system, even in pure evaluation. Files that evaluate to a function get `system` and `supportedSystems = [ system ]` when they declare those arguments.

use std::collections::BTreeMap;

use gradient_util::nix_literal::nix_string;
use gradient_wire::types::NixChannelInputPinned;
use serde_json::{Value, json};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExistingNixFiles {
    pub has_flake_nix: bool,
    pub has_default_nix: bool,
    pub has_shell_nix: bool,
    pub has_release_nix: bool,
}

pub fn applies(existing: &ExistingNixFiles) -> bool {
    !existing.has_flake_nix
        && (existing.has_default_nix || existing.has_shell_nix || existing.has_release_nix)
}

pub fn generate_flake_nix(
    channels: &[NixChannelInputPinned],
    existing: &ExistingNixFiles,
) -> String {
    let mut inputs = String::new();
    let mut lookup_path = String::new();
    for channel in channels {
        let name = nix_string(&channel.name);
        let url = nix_string(&channel.url);
        inputs.push_str(&format!(
            "  inputs.{name} = {{ type = \"tarball\"; url = {url}; flake = false; }};\n"
        ));
        lookup_path.push_str(&format!(
            "        {{ prefix = {name}; path = inputs.{name}.outPath; }}\n"
        ));
    }
    let mut outputs = String::new();
    if existing.has_default_nix {
        outputs.push_str(
            "      legacyPackages = perSystem (system: normalise (load system ./default.nix));\n",
        );
    }
    if existing.has_release_nix {
        outputs.push_str(
            "      hydraJobs = perSystem (system: normalise (load system ./release.nix));\n",
        );
    }
    if existing.has_shell_nix {
        outputs.push_str(
            "      devShells = perSystem (system: { default = load system ./shell.nix; });\n",
        );
    }

    format!(
        r#"{{
{inputs}
  outputs = inputs:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      lookupPath = [
{lookup_path}      ];
      scopeFor = system:
        let scope = {{
          __nixPath = lookupPath;
          import = path: builtins.scopedImport scope path;
          builtins = builtins // {{ currentSystem = system; import = scope.import; }};
        }}; in scope;
      load = system: file:
        let value = builtins.scopedImport (scopeFor system) file;
        in if builtins.isFunction value
          then value (builtins.intersectAttrs (builtins.functionArgs value) {{ inherit system; supportedSystems = [ system ]; }})
          else value;
      normalise = value:
        if builtins.isList value then
          builtins.listToAttrs (builtins.genList (index: {{ name = toString index; value = builtins.elemAt value index; }}) (builtins.length value))
        else if builtins.isAttrs value && value.type or null == "derivation" then {{ default = value; }}
        else value;
      perSystem = f: builtins.listToAttrs (map (system: {{ name = system; value = f system; }}) systems);
    in {{
{outputs}    }};
}}
"#
    )
}

pub fn generate_flake_lock(channels: &[NixChannelInputPinned]) -> String {
    let mut nodes = BTreeMap::new();
    let mut root_inputs = BTreeMap::new();
    for channel in channels {
        let key = if channel.name == "root" {
            (2..)
                .map(|suffix| format!("root_{suffix}"))
                .find(|key| channels.iter().all(|other| &other.name != key))
                .expect("finitely many channels leave a free suffix")
        } else {
            channel.name.clone()
        };
        root_inputs.insert(channel.name.clone(), Value::String(key.clone()));
        nodes.insert(
            key,
            json!({
                "flake": false,
                "locked": {
                    "lastModified": channel.pin.last_modified,
                    "narHash": channel.pin.nar_hash,
                    "type": "tarball",
                    "url": channel.pin.locked_url,
                },
                "original": {
                    "type": "tarball",
                    "url": channel.url,
                },
            }),
        );
    }
    nodes.insert("root".to_owned(), json!({ "inputs": root_inputs }));
    let lock = json!({ "nodes": nodes, "root": "root", "version": 7 });
    let mut text = serde_json::to_string_pretty(&lock).expect("a JSON value always serializes");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests;
