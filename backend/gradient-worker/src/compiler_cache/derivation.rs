/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use bytes::Bytes;
use gradient_derivation::{Derivation, DrvOutputSpec};
use gradient_util::store_path::strip_store_prefix;
use harmonia_store_derivation::derivation::{
    BasicDerivation, DerivationOutput as DaemonOutput, DerivationOutputs, StructuredAttrs,
};
use harmonia_store_path::{StorePath, StorePathSet};
use std::collections::BTreeMap;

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

pub fn with_setup_script(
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
        with_setup_script(drv, "hello-1.0", store_paths(&[SOURCE]), "SCRIPT")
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
            let changed = with_setup_script(&drv, "hello-1.0", StorePathSet::new(), "SCRIPT");
            assert_eq!(changed.unwrap(), None);
        }
    }
}
