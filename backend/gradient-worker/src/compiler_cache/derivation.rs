/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use bytes::Bytes;
use gradient_derivation::{Derivation, DrvOutputSpec};
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use harmonia_store_derivation::derivation::{
    BasicDerivation, DerivationOutput as DaemonOutput, DerivationOutputs, StructuredAttrs,
};
use harmonia_store_path::{StorePath, StorePathSet};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

const STORE_PREFIX: &str = "/nix/store/";

pub fn input_store_paths(
    drv: &Derivation,
    read_drv: impl Fn(&str) -> Result<Derivation>,
) -> Result<Option<StorePathSet>> {
    let mut paths = drv
        .input_sources
        .iter()
        .map(|path| store_path(path))
        .collect::<Result<StorePathSet>>()?;
    for input in &drv.input_derivations {
        if !input.produced.is_empty() {
            return Ok(None);
        }
        let input_drv = read_drv(&input.path)?;
        let outputs: Vec<&str> = input_drv.requested_output_paths(&input.outputs).collect();
        if outputs.len() != input.outputs.len() {
            return Ok(None);
        }
        for path in outputs {
            paths.insert(store_path(path)?);
        }
    }
    Ok(Some(paths))
}

pub fn with_post_hook(
    drv: &Derivation,
    name: &str,
    inputs: StorePathSet,
    script: &str,
) -> Result<Option<BasicDerivation>> {
    if drv.attr_string("stdenv").is_none() {
        return Ok(None);
    }
    let mut outputs = DerivationOutputs::new();
    for output in &drv.outputs {
        let DrvOutputSpec::InputAddressed { path } = output.as_spec() else {
            return Ok(None);
        };
        outputs.insert(
            output.name.parse()?,
            DaemonOutput::InputAddressed(store_path(path)?),
        );
    }

    let post_hook = format!(
        "{}\n{script}",
        drv.attr_string("postHook").unwrap_or_default()
    );
    let mut env: BTreeMap<Bytes, Bytes> = drv
        .environment
        .iter()
        .map(|(key, value)| (bytes(key), bytes(value)))
        .collect();
    let structured_attrs = match env.remove("__json".as_bytes()) {
        Some(json) => {
            let mut attrs: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&json)
                    .context("the structured attributes of the derivation are not a JSON object")?;
            attrs.insert("postHook".to_owned(), post_hook.into());
            Some(StructuredAttrs::from_json_text_keeping_original_text(
                serde_json::to_string(&attrs)?,
            )?)
        }
        None => {
            env.insert(bytes("postHook"), post_hook.into());
            None
        }
    };

    Ok(Some(BasicDerivation {
        name: name.parse()?,
        outputs,
        inputs,
        platform: bytes(&drv.system),
        builder: bytes(&drv.builder),
        args: drv.args.iter().map(|arg| bytes(arg)).collect(),
        env,
        structured_attrs,
    }))
}

pub fn hash_without_source_version(
    drv: &Derivation,
    name: &str,
    inputs: &StorePathSet,
    script: &str,
) -> String {
    let mut attributes: BTreeMap<String, String> = drv
        .environment
        .iter()
        .filter(|(key, _)| *key != "__json")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(json) = drv.environment.get("__json") {
        let structured: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(json).unwrap_or_default();
        attributes.extend(
            structured
                .into_iter()
                .map(|(key, value)| (key, value.to_string())),
        );
    }

    let sources: Vec<String> = ["src", "srcs"]
        .iter()
        .filter_map(|key| attributes.remove(*key))
        .flat_map(|value| find_store_paths(&value))
        .collect();
    let output_names = drv.outputs.iter().map(|output| output.name.as_str());
    for key in ["version", "name"].into_iter().chain(output_names) {
        attributes.remove(key);
    }
    for value in attributes.values_mut() {
        for source in &sources {
            *value = value.replace(source, "");
        }
    }
    let inputs: Vec<String> = inputs
        .iter()
        .map(|path| nix_store_path(&path.to_string()))
        .filter(|path| !sources.contains(path))
        .collect();
    let pname = gradient_derivation::derive_pname(drv.attr_string("pname").as_deref(), name)
        .unwrap_or_default();

    let mut hash = Sha256::new();
    hash_length_prefixed_texts(&mut hash, [script, &drv.system, &pname, &drv.builder]);
    hash_length_prefixed_texts(&mut hash, drv.args.iter().map(String::as_str));
    hash_length_prefixed_texts(&mut hash, attributes.keys().map(String::as_str));
    hash_length_prefixed_texts(&mut hash, attributes.values().map(String::as_str));
    hash_length_prefixed_texts(&mut hash, inputs.iter().map(String::as_str));
    hex::encode(hash.finalize())
}

fn hash_length_prefixed_texts<'t>(
    hash: &mut Sha256,
    texts: impl IntoIterator<Item = &'t str, IntoIter: ExactSizeIterator>,
) {
    let texts = texts.into_iter();
    hash.update((texts.len() as u64).to_le_bytes());
    for text in texts {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text);
    }
}

fn find_store_paths(text: &str) -> Vec<String> {
    text.split(STORE_PREFIX)
        .skip(1)
        .map(|rest| {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && !"+-._?=".contains(c))
                .unwrap_or(rest.len());
            nix_store_path(&rest[..end])
        })
        .collect()
}

fn store_path(path: &str) -> Result<StorePath> {
    StorePath::from_base_path(strip_store_prefix(path))
        .with_context(|| format!("invalid store path in derivation: {path}"))
}

fn bytes(text: &str) -> Bytes {
    Bytes::copy_from_slice(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_derivation::{Derivation, DerivationOutput, InputDrv, ProducedDrv};
    use harmonia_store_derivation::derivation::DerivationOutput as DaemonOutput;
    use serde_json::json;
    use std::collections::HashMap;

    const OUT: &str = "/nix/store/00000000000000000000000000000000-hello-1.0";
    const SOURCE: &str = "/nix/store/11111111111111111111111111111111-source";
    const COMPILER: &str = "/nix/store/22222222222222222222222222222222-rustc";
    const COMPILER_DEV: &str = "/nix/store/33333333333333333333333333333333-rustc-dev";
    const COMPILER_DRV: &str = "/nix/store/44444444444444444444444444444444-rustc.drv";
    const STDENV: &str = "/nix/store/55555555555555555555555555555555-stdenv";

    fn output(name: &str, path: &str) -> DerivationOutput {
        DerivationOutput {
            name: name.to_owned(),
            path: path.to_owned(),
            hash_algo: String::new(),
            hash: String::new(),
        }
    }

    fn plain(attributes: &[(&str, &str)]) -> Derivation {
        Derivation {
            outputs: vec![output("out", OUT)],
            input_derivations: vec![InputDrv::new(COMPILER_DRV, vec!["out".to_owned()])],
            input_sources: vec![SOURCE.to_owned()],
            system: "x86_64-linux".to_owned(),
            builder: "/bin/bash".to_owned(),
            args: vec!["-e".to_owned(), "builder.sh".to_owned()],
            environment: attributes
                .iter()
                .copied()
                .chain([("stdenv", STDENV), ("out", OUT)])
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    fn structured(attributes: serde_json::Value) -> Derivation {
        Derivation {
            environment: HashMap::from([
                ("__json".to_owned(), attributes.to_string()),
                ("out".to_owned(), OUT.to_owned()),
            ]),
            ..plain(&[])
        }
    }

    fn store_paths(paths: &[&str]) -> StorePathSet {
        paths.iter().map(|path| store_path(path).unwrap()).collect()
    }

    fn changed(drv: &Derivation) -> BasicDerivation {
        with_post_hook(drv, "hello-1.0", store_paths(&[SOURCE]), "SCRIPT")
            .unwrap()
            .expect("derivation can use the cache")
    }

    fn env<'d>(drv: &'d BasicDerivation, key: &str) -> Option<&'d str> {
        drv.env
            .get(key.as_bytes())
            .map(|value| std::str::from_utf8(value).unwrap())
    }

    #[test]
    fn inputs_are_sources_and_wanted_outputs() {
        let compiler = Derivation {
            outputs: vec![output("out", COMPILER), output("dev", COMPILER_DEV)],
            ..plain(&[])
        };
        let inputs = input_store_paths(&plain(&[]), |path| {
            assert_eq!(path, COMPILER_DRV);
            Ok(compiler.clone())
        });
        assert_eq!(inputs.unwrap(), Some(store_paths(&[SOURCE, COMPILER])));
    }

    #[test]
    fn input_without_output_path_gives_none() {
        let content_addressed = Derivation {
            outputs: vec![output("out", "")],
            ..plain(&[])
        };
        let inputs = input_store_paths(&plain(&[]), |_| Ok(content_addressed.clone()));
        assert_eq!(inputs.unwrap(), None);

        let mut dynamic = plain(&[]);
        dynamic.input_derivations[0].produced = vec![ProducedDrv::default()];
        let inputs = input_store_paths(&dynamic, |_| Ok(plain(&[])));
        assert_eq!(inputs.unwrap(), None);
    }

    #[test]
    fn plain_script_follows_existing_post_hook() {
        let drv = changed(&plain(&[("postHook", "echo first")]));
        assert_eq!(env(&drv, "postHook"), Some("echo first\nSCRIPT"));
        assert_eq!(drv.structured_attrs, None);
    }

    #[test]
    fn plain_without_post_hook_gets_script() {
        assert_eq!(env(&changed(&plain(&[])), "postHook"), Some("\nSCRIPT"));
    }

    #[test]
    fn structured_script_lands_in_json() {
        let drv = changed(&structured(
            json!({ "stdenv": STDENV, "postHook": "echo first" }),
        ));
        let attributes = &drv
            .structured_attrs
            .as_ref()
            .unwrap()
            .structured_attributes();
        assert_eq!(attributes["postHook"], "echo first\nSCRIPT");
        assert_eq!(attributes["stdenv"], STDENV);
        assert_eq!(env(&drv, "__json"), None);
        assert_eq!(env(&drv, "out"), Some(OUT));
    }

    #[test]
    fn output_paths_stay() {
        let drv = changed(&plain(&[]));
        assert_eq!(
            drv.outputs[&"out".parse().unwrap()],
            DaemonOutput::InputAddressed(store_path(OUT).unwrap())
        );
        assert_eq!(drv.name.to_string(), "hello-1.0");
        assert_eq!(drv.inputs, store_paths(&[SOURCE]));
        assert_eq!(drv.platform, "x86_64-linux");
        assert_eq!(drv.builder, "/bin/bash");
        assert_eq!(drv.args, ["-e", "builder.sh"]);
    }

    #[test]
    fn unsupported_derivations_give_none() {
        let mut fixed_output = plain(&[]);
        fixed_output.outputs[0].hash_algo = "sha256".to_owned();
        fixed_output.outputs[0].hash = "2cf24dba".to_owned();
        let mut content_addressed = plain(&[]);
        content_addressed.outputs[0].path = String::new();
        content_addressed.outputs[0].hash_algo = "r:sha256".to_owned();
        let mut without_stdenv = plain(&[]);
        without_stdenv.environment.remove("stdenv");

        for drv in [fixed_output, content_addressed, without_stdenv] {
            let changed = with_post_hook(&drv, "hello-1.0", StorePathSet::new(), "SCRIPT");
            assert_eq!(changed.unwrap(), None);
        }
    }

    mod hash_without_source_version {
        use super::*;

        const NEXT_OUT: &str = "/nix/store/66666666666666666666666666666666-hello-2.0";
        const NEXT_SOURCE: &str = "/nix/store/77777777777777777777777777777777-source";

        fn folder(drv: &Derivation, name: &str, inputs: &[&str]) -> String {
            hash_without_source_version(drv, name, &store_paths(inputs), "SCRIPT")
        }

        fn with_output(drv: Derivation, path: &str) -> Derivation {
            let mut drv = drv;
            drv.outputs = vec![output("out", path)];
            drv.environment.insert("out".to_owned(), path.to_owned());
            drv
        }

        #[test]
        fn new_source_keeps_the_name() {
            let versions = [
                (OUT, SOURCE, "1.0", "hello-1.0"),
                (NEXT_OUT, NEXT_SOURCE, "2.0", "hello-2.0"),
            ];
            let [first, second] = versions.map(|(out, src, version, name)| {
                let attributes = [("src", src), ("version", version), ("name", name)];
                folder(
                    &with_output(plain(&attributes), out),
                    name,
                    &[src, COMPILER],
                )
            });
            assert_eq!(first, second);
            assert_eq!(first.len(), 64);

            let [first, second] = versions.map(|(out, src, version, name)| {
                let attributes = json!({
                    "stdenv": STDENV, "srcs": [src], "version": version, "name": name,
                });
                folder(
                    &with_output(structured(attributes), out),
                    name,
                    &[src, COMPILER],
                )
            });
            assert_eq!(first, second);
        }

        #[test]
        fn source_inside_another_attribute_keeps_the_name() {
            let [first, second] = [SOURCE, NEXT_SOURCE].map(|src| {
                let lock = format!("{src}/Cargo.lock");
                let drv = plain(&[("src", src), ("cargoLock", &lock)]);
                folder(&drv, "hello-1.0", &[src, COMPILER])
            });
            assert_eq!(first, second);
        }

        #[test]
        fn source_sub_folder_keeps_the_name() {
            let [first, second] = [SOURCE, NEXT_SOURCE].map(|src| {
                let drv = plain(&[("src", &format!("{src}/backend"))]);
                folder(&drv, "hello-1.0", &[src, COMPILER])
            });
            assert_eq!(first, second);
        }

        #[test]
        fn other_input_changes_the_name() {
            let drv = plain(&[("src", SOURCE)]);
            assert_ne!(
                folder(&drv, "hello-1.0", &[SOURCE, COMPILER]),
                folder(&drv, "hello-1.0", &[SOURCE, COMPILER_DEV]),
            );
        }

        #[test]
        fn other_flag_changes_the_name() {
            let [first, second] = ["--release", "--workspace"].map(|flag| {
                let drv = plain(&[("cargoExtraArgs", flag)]);
                folder(&drv, "hello-1.0", &[COMPILER])
            });
            assert_ne!(first, second);
        }

        #[test]
        fn other_script_changes_the_name() {
            let [first, second] = ["SCRIPT", "OTHER"].map(|script| {
                hash_without_source_version(
                    &plain(&[]),
                    "hello-1.0",
                    &store_paths(&[COMPILER]),
                    script,
                )
            });
            assert_ne!(first, second);
        }
    }
}
