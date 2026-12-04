/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! This module can write `flake.nix` and `flake.lock` for repositories without a `flake.nix`. The `default.nix` file is `legacyPackages.<system>`. The `shell.nix` file is `devShells.<system>.default`. All files pass through `builtins.scopedImport`. Lookups of `<name>` resolve to the project's Nix channels (the locked tarball inputs of the flake). `builtins.currentSystem` is present for each system even in pure evaluation.

use std::collections::BTreeMap;

use gradient_util::nix_literal::nix_string;
use gradient_wire::types::NixChannelInputPinned;
use serde_json::{Value, json};

pub fn applies(enabled: bool, has_flake_nix: bool, has_default: bool, has_shell: bool) -> bool {
    enabled && !has_flake_nix && (has_default || has_shell)
}

pub fn generate_flake_nix(
    channels: &[NixChannelInputPinned],
    has_default: bool,
    has_shell: bool,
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
    if has_default {
        outputs.push_str(
            "      legacyPackages = perSystem (system: normalise (load system ./default.nix));\n",
        );
    }
    if has_shell {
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
        in if builtins.isFunction value then value {{ }} else value;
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
