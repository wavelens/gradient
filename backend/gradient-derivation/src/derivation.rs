/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::drv_output_spec::DrvOutputSpec;
use anyhow::{Result, anyhow};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use std::collections::{BTreeMap, HashMap};

const JSON_ATTRIBUTES_ENV: &str = "__json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationOutput {
    pub name: String,
    pub path: String,
    pub hash_algo: String,
    pub hash: String,
}

#[derive(Debug, Clone)]
pub struct Derivation {
    pub outputs: Vec<DerivationOutput>,
    pub input_derivations: Vec<InputDrv>,
    pub input_sources: Vec<String>,
    pub system: String,
    pub builder: String,
    pub args: Vec<String>,
    pub environment: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildMeta {
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub prefer_local_build: bool,
    pub is_fixed_output: bool,
    pub required_features: Vec<String>,
}

impl Derivation {
    /// Nix is keeping every attribute in the `__json` blob of a `__structuredAttrs` derivation.
    /// Attribute extraction must read that blob before the flat env.
    pub fn parse_json_attributes(&self) -> DerivationAttributesWithStructuredJsonFallback<'_> {
        DerivationAttributesWithStructuredJsonFallback {
            derivation: self,
            structured: self
                .environment
                .get(JSON_ATTRIBUTES_ENV)
                .and_then(|s| serde_json::from_str(s).ok()),
        }
    }

    pub fn attr_string(&self, key: &str) -> Option<String> {
        self.parse_json_attributes().attr_string(key)
    }

    pub fn required_system_features(&self) -> Vec<String> {
        self.parse_json_attributes().required_system_features()
    }

    pub fn allow_substitutes(&self) -> bool {
        self.parse_json_attributes().allow_substitutes()
    }

    pub fn build_meta(&self) -> BuildMeta {
        self.parse_json_attributes().build_meta()
    }

    pub fn requested_output_paths<'d>(
        &'d self,
        requested: &'d [String],
    ) -> impl Iterator<Item = &'d str> {
        self.outputs
            .iter()
            .filter(|o| !o.path.is_empty() && requested.contains(&o.name))
            .map(|o| o.path.as_str())
    }

    /// nixpkgs `requireFile` derivations build nothing. The `restrict-message` builder can only
    /// show where to download the file and then exit with a failure.
    pub fn manual_file(&self) -> Option<FileToAddByHand<'_>> {
        let runs_restrict_message = std::iter::once(&self.builder)
            .chain(&self.args)
            .any(|program| program.ends_with("-restrict-message"));
        let [output] = self.outputs.as_slice() else {
            return None;
        };
        let DrvOutputSpec::FixedOutput { hash_algo, .. } = output.as_spec() else {
            return None;
        };
        let hash_method = hash_algo.parse().ok()?;
        let (_, file_name) = output.path.rsplit('/').next()?.split_once('-')?;
        runs_restrict_message.then(|| FileToAddByHand {
            store_path: &output.path,
            file_name,
            hash_method,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileToAddByHand<'d> {
    pub store_path: &'d str,
    pub file_name: &'d str,
    pub hash_method: ContentAddressMethodAlgorithm,
}

pub struct DerivationAttributesWithStructuredJsonFallback<'d> {
    derivation: &'d Derivation,
    structured: Option<serde_json::Value>,
}

impl DerivationAttributesWithStructuredJsonFallback<'_> {
    fn env(&self, key: &str) -> Option<&String> {
        self.derivation.environment.get(key)
    }

    fn attr_strings(&self, key: &str) -> Vec<String> {
        match &self.structured {
            Some(a) => a
                .get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            None => self
                .env(key)
                .map(|v| v.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
        }
    }

    pub fn all_attribute_strings(&self, key: &str) -> Vec<String> {
        fn collect(value: &serde_json::Value, strings: &mut Vec<String>) {
            match value {
                serde_json::Value::String(text) => {
                    strings.extend(text.split_whitespace().map(str::to_owned));
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        collect(value, strings);
                    }
                }
                _ => {}
            }
        }
        let mut strings = Vec::new();
        match &self.structured {
            Some(attributes) => {
                if let Some(value) = attributes.get(key) {
                    collect(value, &mut strings);
                }
            }
            None => {
                if let Some(text) = self.env(key) {
                    strings.extend(text.split_whitespace().map(str::to_owned));
                }
            }
        }
        strings
    }

    fn attr_bool(&self, key: &str) -> Option<bool> {
        match &self.structured {
            Some(a) => a.get(key).map(|v| match v {
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::String(s) => matches!(s.trim(), "1" | "true"),
                serde_json::Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
                _ => false,
            }),
            None => self.env(key).map(|v| matches!(v.trim(), "1" | "true")),
        }
    }

    fn attr_u64(&self, key: &str) -> Option<u64> {
        match &self.structured {
            Some(a) => a.get(key).and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            }),
            None => self.env(key).and_then(|v| v.trim().parse().ok()),
        }
    }

    pub fn all_attributes(&self) -> BTreeMap<&str, String> {
        let environment = self.derivation.environment.iter();
        let environment = environment
            .filter(|(key, _)| self.structured.is_none() || *key != JSON_ATTRIBUTES_ENV)
            .map(|(key, value)| (key.as_str(), value.clone()));
        let structured = self.structured.as_ref().and_then(|value| value.as_object());
        let structured = structured
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.as_str(), value.to_string()));
        environment.chain(structured).collect()
    }

    pub fn attr_string(&self, key: &str) -> Option<String> {
        match &self.structured {
            Some(attrs) => attrs.get(key)?.as_str().map(str::to_owned),
            None => self.env(key).cloned(),
        }
    }

    pub fn required_system_features(&self) -> Vec<String> {
        self.attr_strings("requiredSystemFeatures")
    }

    /// Nix is serializing `allowSubstitutes = false` as `""` in the flat env and as JSON `false` in
    /// structured attrs. An absent attribute is allowing substitution.
    pub fn allow_substitutes(&self) -> bool {
        self.attr_bool("allowSubstitutes").unwrap_or(true)
    }

    pub fn build_meta(&self) -> BuildMeta {
        BuildMeta {
            timeout_secs: self.attr_u64("timeout"),
            max_silent_secs: self.attr_u64("maxSilent"),
            prefer_local_build: self.attr_bool("preferLocalBuild").unwrap_or(false),
            is_fixed_output: self
                .derivation
                .outputs
                .iter()
                .any(|o| matches!(o.as_spec(), DrvOutputSpec::FixedOutput { .. })),
            required_features: self.required_system_features(),
        }
    }
}

pub fn derive_pname(env_pname: Option<&str>, name: &str) -> Option<String> {
    if let Some(p) = env_pname
        && !p.is_empty()
    {
        return Some(p.to_owned());
    }

    if name.is_empty() {
        return None;
    }

    match name.rsplit_once('-') {
        Some((prefix, version)) if version.chars().next().is_some_and(|c| c.is_ascii_digit()) => {
            Some(prefix.to_owned())
        }
        _ => Some(name.to_owned()),
    }
}

fn parse_string(s: &str) -> Result<(String, &str)> {
    let s = s.trim_start();
    let s = s
        .strip_prefix('"')
        .ok_or_else(|| anyhow!("expected '\"'"))?;
    let mut result = String::new();
    let mut iter = s.char_indices();
    loop {
        match iter.next() {
            Some((i, '"')) => return Ok((result, &s[i + 1..])),
            Some((_, '\\')) => match iter.next() {
                Some((_, 'n')) => result.push('\n'),
                Some((_, 't')) => result.push('\t'),
                Some((_, 'r')) => result.push('\r'),
                Some((_, c)) => result.push(c),
                None => return Err(anyhow!("unexpected end of input inside escape")),
            },
            Some((_, c)) => result.push(c),
            None => return Err(anyhow!("unterminated string literal")),
        }
    }
}

fn comma(s: &str) -> Result<&str> {
    expect(s, ',', "','").map(str::trim_start)
}

fn expect<'a>(s: &'a str, token: char, what: &str) -> Result<&'a str> {
    s.trim_start()
        .strip_prefix(token)
        .ok_or_else(|| anyhow!("expected {what}"))
}

fn parse_list<'a, T>(
    s: &'a str,
    what: &str,
    mut item: impl FnMut(&'a str) -> Result<(T, &'a str)>,
) -> Result<(Vec<T>, &'a str)> {
    let mut s = expect(s, '[', &format!("'[' for {what}"))?;
    let mut items = Vec::new();
    loop {
        s = s.trim_start();
        if let Some(r) = s.strip_prefix(']') {
            return Ok((items, r));
        }
        if let Some(r) = s.strip_prefix(',') {
            s = r.trim_start();
        }
        if let Some(r) = s.strip_prefix(']') {
            return Ok((items, r));
        }
        let (parsed, r) = item(s)?;
        items.push(parsed);
        s = r;
    }
}

fn parse_outputs(s: &str) -> Result<(Vec<DerivationOutput>, &str)> {
    parse_list(s, "outputs", |s| {
        let s = expect(s, '(', "'(' for output entry")?;
        let (name, r) = parse_string(s)?;
        let (path, r) = parse_string(comma(r)?)?;
        let (hash_algo, r) = parse_string(comma(r)?)?;
        let (hash, r) = parse_string(comma(r)?)?;
        let r = expect(r, ')', "')' to close output entry")?;
        let output = DerivationOutput {
            name,
            path,
            hash_algo,
            hash,
        };
        Ok((output, r))
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputDrv {
    pub path: String,
    pub outputs: Vec<String>,
    pub produced: Vec<ProducedDrv>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProducedDrv {
    pub output: String,
    pub outputs: Vec<String>,
    pub produced: Vec<ProducedDrv>,
}

impl InputDrv {
    pub fn new(path: impl Into<String>, outputs: Vec<String>) -> Self {
        Self {
            path: path.into(),
            outputs,
            produced: Vec::new(),
        }
    }
}

const MAX_DYNAMIC_DERIVATION_DEPTH: usize = 32;

fn parse_input_drvs(s: &str, max_depth: usize) -> Result<(Vec<InputDrv>, &str)> {
    parse_list(s, "inputDrvs", |s| {
        let s = expect(s, '(', "'(' for inputDrv entry")?;
        let (path, r) = parse_string(s)?;
        let ((outputs, produced), r) = parse_wanted_outputs(comma(r)?, 0, max_depth)?;
        let r = expect(r, ')', "')' to close inputDrv entry")?;
        let input = InputDrv {
            path,
            outputs,
            produced,
        };
        Ok((input, r))
    })
}

type WantedOutputs = (Vec<String>, Vec<ProducedDrv>);

fn parse_wanted_outputs(s: &str, depth: usize, max_depth: usize) -> Result<(WantedOutputs, &str)> {
    let Some(s) = s.trim_start().strip_prefix('(') else {
        let (outputs, r) = parse_string_list(s)?;
        return Ok(((outputs, Vec::new()), r));
    };
    anyhow::ensure!(
        depth < max_depth,
        "Dynamic derivations in this derivation file nest deeper than the format allows. The limit is {max_depth}."
    );
    let (outputs, r) = parse_string_list(s)?;
    let (produced, r) = parse_list(comma(r)?, "produced derivations", |s| {
        let s = expect(s, '(', "'(' for a produced derivation")?;
        let (output, r) = parse_string(s)?;
        let ((outputs, produced), r) = parse_wanted_outputs(comma(r)?, depth + 1, max_depth)?;
        let r = expect(r, ')', "')' to close a produced derivation")?;
        let drv = ProducedDrv {
            output,
            outputs,
            produced,
        };
        Ok((drv, r))
    })?;
    let r = expect(r, ')', "')' to close wanted outputs")?;
    Ok(((outputs, produced), r))
}

fn parse_string_list(s: &str) -> Result<(Vec<String>, &str)> {
    parse_list(s, "string list", parse_string)
}

fn parse_env(s: &str) -> Result<(HashMap<String, String>, &str)> {
    let (entries, r) = parse_list(s, "env list", |s| {
        let s = expect(s, '(', "'(' for env entry")?;
        let (key, r) = parse_string(s)?;
        let (value, r) = parse_string(comma(r)?)?;
        let r = expect(r, ')', "')' to close env entry")?;
        Ok(((key, value), r))
    })?;
    let mut environment = HashMap::with_capacity(entries.len());
    for (key, value) in entries {
        if environment.contains_key(&key) {
            anyhow::bail!(
                "Duplicate assignments of environment variable {key} in the derivation file."
            );
        }
        environment.insert(key, value);
    }
    Ok((environment, r))
}

fn strip_header(content: &str) -> Result<(&str, usize)> {
    if let Some(s) = content.strip_prefix("Derive(") {
        return Ok((s, 0));
    }
    let s = content.strip_prefix("DrvWithVersion(").ok_or_else(|| {
        anyhow!("not a derivation file: does not start with 'Derive(' or 'DrvWithVersion('")
    })?;
    let (version, r) = parse_string(s)?;
    anyhow::ensure!(
        version == "xp-dyn-drv",
        "unsupported derivation version '{version}'"
    );
    Ok((comma(r)?, MAX_DYNAMIC_DERIVATION_DEPTH))
}

pub fn parse_drv(content: &[u8]) -> Result<Derivation> {
    let content = std::str::from_utf8(content)
        .map_err(|e| anyhow!("drv is not valid UTF-8: {}", e))?
        .trim();

    let (mut s, max_depth) = strip_header(content)?;

    let (outputs, r) = parse_outputs(s)?;
    let mut names = std::collections::HashSet::with_capacity(outputs.len());
    if let Some(name) = outputs.iter().map(|o| &o.name).find(|n| !names.insert(*n)) {
        anyhow::bail!("There are multiple entries for output {name} in the derivation file.");
    }
    s = comma(r)?;
    let (input_derivations, r) = parse_input_drvs(s, max_depth)?;
    s = comma(r)?;
    let (input_sources, r) = parse_string_list(s)?;
    s = comma(r)?;
    let (system, r) = parse_string(s)?;
    s = comma(r)?;
    let (builder, r) = parse_string(s)?;
    s = comma(r)?;
    let (args, r) = parse_string_list(s)?;
    s = comma(r)?;
    let (environment, r) = parse_env(s)?;
    anyhow::ensure!(
        expect(r, ')', "')' to close the derivation")?
            .trim_start()
            .is_empty(),
        "Found data after the closing bracket of the derivation file."
    );

    Ok(Derivation {
        outputs,
        input_derivations,
        input_sources,
        system,
        builder,
        args,
        environment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harmonia_utils_hash::Algorithm;

    const EXAMPLE: &[u8] = br#"Derive([("out","/nix/store/abc-hello","","")],[("/nix/store/xyz.drv",["out"])],["/nix/store/src"],"x86_64-linux","/nix/store/bash",["-e","/nix/store/builder.sh"],[("name","hello"),("requiredSystemFeatures","kvm big-parallel"),("system","x86_64-linux")])"#;

    #[test]
    fn parse_drv_reads_every_field() {
        let drv = parse_drv(EXAMPLE).unwrap();
        assert_eq!(drv.system, "x86_64-linux");
        assert_eq!(drv.builder, "/nix/store/bash");
        assert_eq!(drv.args, vec!["-e", "/nix/store/builder.sh"]);
        assert_eq!(drv.outputs.len(), 1);
        assert_eq!(drv.outputs[0].name, "out");
        assert_eq!(drv.outputs[0].path, "/nix/store/abc-hello");
        assert_eq!(drv.input_derivations.len(), 1);
        assert_eq!(
            drv.input_derivations,
            vec![InputDrv::new("/nix/store/xyz.drv", vec!["out".into()])]
        );
        assert_eq!(drv.input_sources, vec!["/nix/store/src"]);
        assert_eq!(drv.environment["name"], "hello");

        let sparse = br#"Derive([("out","/nix/store/abc-hello","","")],[],["/nix/store/src"],"aarch64-linux","/nix/store/bash",[],[("name","hello")])"#;
        let sparse = parse_drv(sparse).unwrap();
        assert_eq!(sparse.system, "aarch64-linux");
        assert!(sparse.required_system_features().is_empty());
    }

    const META_DRV: &[u8] = br#"Derive([("out","/nix/store/abc-hello","","")],[],["/nix/store/src"],"x86_64-linux","/nix/store/bash",[],[("name","hello"),("requiredSystemFeatures","kvm"),("timeout","3600"),("maxSilent","1800"),("preferLocalBuild","1")])"#;

    #[test]
    fn build_meta_reads_flat_env_fields_and_edges() {
        let meta = parse_drv(META_DRV).unwrap().build_meta();
        assert_eq!(meta.timeout_secs, Some(3600));
        assert_eq!(meta.max_silent_secs, Some(1800));
        assert!(meta.prefer_local_build);
        assert_eq!(meta.required_features, vec!["kvm"]);

        let defaults = parse_drv(EXAMPLE).unwrap().build_meta();
        assert_eq!(defaults.timeout_secs, None);
        assert_eq!(defaults.max_silent_secs, None);
        assert!(!defaults.prefer_local_build);
        assert_eq!(defaults.required_features, vec!["kvm", "big-parallel"]);

        let true_drv = br#"Derive([("out","/nix/store/abc-hello","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x"),("preferLocalBuild","true")])"#;
        assert!(parse_drv(true_drv).unwrap().build_meta().prefer_local_build);

        let bad = br#"Derive([("out","/nix/store/abc-hello","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x"),("timeout","forever")])"#;
        assert_eq!(parse_drv(bad).unwrap().build_meta().timeout_secs, None);
    }

    #[test]
    fn manual_file_finds_the_file_of_a_require_file_derivation() {
        let flat = br#"Derive([("out","/nix/store/abc-Tern-0.9.42.tar.gz","sha256","e3b0")],[],[],"x86_64-linux","/nix/store/bash",["-e","/nix/store/stdenv.sh","/nix/store/def-restrict-message"],[("name","Tern-0.9.42.tar.gz")])"#;
        assert_eq!(
            parse_drv(flat).unwrap().manual_file(),
            Some(FileToAddByHand {
                store_path: "/nix/store/abc-Tern-0.9.42.tar.gz",
                file_name: "Tern-0.9.42.tar.gz",
                hash_method: ContentAddressMethodAlgorithm::Flat(Algorithm::SHA256),
            })
        );

        for hash_algo in ["r:sha256", "git:sha1"] {
            let sdk = format!(
                r#"Derive([("out","/nix/store/abc-sdk","{hash_algo}","e3b0")],[],[],"x86_64-linux","/nix/store/def-restrict-message",[],[("name","sdk")])"#
            );
            let drv = parse_drv(sdk.as_bytes()).unwrap();
            let file = drv.manual_file().unwrap();
            assert_eq!(file.hash_method.to_string(), hash_algo);
        }

        let fetch = br#"Derive([("out","/nix/store/abc-src","sha256","e3b0")],[],[],"x86_64-linux","/nix/store/bash",["-e","/nix/store/builder.sh"],[("name","src")])"#;
        assert_eq!(parse_drv(fetch).unwrap().manual_file(), None);
        assert_eq!(parse_drv(EXAMPLE).unwrap().manual_file(), None);
    }

    #[test]
    fn build_meta_detects_fixed_output() {
        let fod = br#"Derive([("out","/nix/store/abc-src","sha256","1q2w3e")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","src")])"#;
        assert!(parse_drv(fod).unwrap().build_meta().is_fixed_output);
        assert!(!parse_drv(EXAMPLE).unwrap().build_meta().is_fixed_output);

        let impure = br#"Derive([("out","","r:sha256","impure")],[],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","impure-probe"),("out","/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9"),("system","x86_64-linux")])"#;
        assert!(!parse_drv(impure).unwrap().build_meta().is_fixed_output);
    }

    const STRUCTURED_ATTRS_DRV: &[u8] = br#"Derive([("out","/nix/store/cbir-git-minimal-2.54.0","","")],[],["/nix/store/src"],"x86_64-linux","/nix/store/bash",["-e","/nix/store/builder.sh"],[("__json","{\"requiredSystemFeatures\":[\"gccarch-skylake\"],\"preferLocalBuild\":true,\"timeout\":3600,\"allowSubstitutes\":false}"),("__structuredAttrs","1"),("name","git-minimal-2.54.0"),("out","/nix/store/cbir-git-minimal-2.54.0"),("system","x86_64-linux")])"#;

    #[test]
    fn structured_attrs_override_the_flat_env() {
        let drv = parse_drv(STRUCTURED_ATTRS_DRV).unwrap();
        assert_eq!(drv.required_system_features(), vec!["gccarch-skylake"]);

        let meta = drv.build_meta();
        assert_eq!(meta.required_features, vec!["gccarch-skylake"]);
        assert!(meta.prefer_local_build);
        assert_eq!(meta.timeout_secs, Some(3600));

        assert!(!drv.allow_substitutes());
    }

    #[test]
    fn all_attribute_strings_take_one_string_or_a_list() {
        let flat = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/bin/sh",[],[("name","x"),("src","/nix/store/s"),("srcs","/nix/store/a /nix/store/b"),("empty","")])"#;
        let structured = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/bin/sh",[],[("__json","{\"src\":\"/nix/store/s\",\"srcs\":[\"/nix/store/a\",[\"/nix/store/b\",null]],\"empty\":[]}"),("name","x")])"#;
        for text in [flat.as_slice(), structured.as_slice()] {
            let drv = parse_drv(text).unwrap();
            let attributes = drv.parse_json_attributes();
            assert_eq!(attributes.all_attribute_strings("src"), ["/nix/store/s"]);
            assert_eq!(
                attributes.all_attribute_strings("srcs"),
                ["/nix/store/a", "/nix/store/b"]
            );
            for absent in ["empty", "cargoDeps"] {
                assert!(attributes.all_attribute_strings(absent).is_empty());
            }
        }
    }

    #[test]
    fn allow_substitutes_defaults_true_and_parses_false() {
        let absent = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x")])"#;
        assert!(parse_drv(absent).unwrap().allow_substitutes());
        let empty = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x"),("allowSubstitutes","")])"#;
        assert!(!parse_drv(empty).unwrap().allow_substitutes());
        let zero = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x"),("allowSubstitutes","0")])"#;
        assert!(!parse_drv(zero).unwrap().allow_substitutes());
        let on = br#"Derive([("out","/nix/store/a","","")],[],[],"x86_64-linux","/nix/store/bash",[],[("name","x"),("allowSubstitutes","1")])"#;
        assert!(parse_drv(on).unwrap().allow_substitutes());
    }

    #[test]
    fn pname_prefers_env_then_strips_version() {
        assert_eq!(
            derive_pname(Some("hello"), "hello-2.12.1"),
            Some("hello".into())
        );
        assert_eq!(derive_pname(None, "hello-2.12.1"), Some("hello".into()));
        assert_eq!(derive_pname(None, "hello"), Some("hello".into()));
        assert_eq!(
            derive_pname(None, "gcc-wrapper-13.2.0"),
            Some("gcc-wrapper".into())
        );
        assert_eq!(derive_pname(Some(""), "hello-1.0"), Some("hello".into()));
    }

    #[test]
    fn a_dynamic_derivation_reads_the_derivations_its_inputs_produce() {
        let drv = parse_drv(br#"DrvWithVersion("xp-dyn-drv",[("out","","r:sha256","")],[("/nix/store/dddddddddddddddddddddddddddddddd-make-drv.drv",(["lib"],[("out",(["out"],[("out",["dev"])])),("tool",["bin"])])),("/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-plain.drv",["out"])],["/nix/store/i24f448731b7npq79sjjdvm0prk29zzy-src"],"x86_64-linux","/bin/sh",[],[("name","myapp-0.1.0")])"#).unwrap();

        let produced = |output: &str, outputs: &[&str], produced| ProducedDrv {
            output: output.into(),
            outputs: outputs.iter().map(|&o| o.into()).collect(),
            produced,
        };
        assert_eq!(
            drv.input_derivations,
            vec![
                InputDrv {
                    path: "/nix/store/dddddddddddddddddddddddddddddddd-make-drv.drv".into(),
                    outputs: vec!["lib".into()],
                    produced: vec![
                        produced("out", &["out"], vec![produced("out", &["dev"], vec![])]),
                        produced("tool", &["bin"], vec![]),
                    ],
                },
                InputDrv::new(
                    "/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-plain.drv",
                    vec!["out".into()]
                ),
            ]
        );
        assert_eq!(
            drv.input_sources,
            vec!["/nix/store/i24f448731b7npq79sjjdvm0prk29zzy-src"]
        );
        assert_eq!(drv.outputs[0].hash_algo, "r:sha256");
        assert_eq!(drv.environment["name"], "myapp-0.1.0");
    }

    fn derivation_with_nested_inputs(header: &str, depth: usize) -> String {
        format!(
            "{header}[],[(\"/nix/store/dddddddddddddddddddddddddddddddd-a.drv\",{}[\"out\"]{})],[],\"x\",\"b\",[],[])",
            "([],[(\"o\",".repeat(depth),
            ")])".repeat(depth)
        )
    }

    #[test]
    fn deeply_nested_dynamic_derivations_are_rejected() {
        let dynamic = r#"DrvWithVersion("xp-dyn-drv","#;
        parse_drv(derivation_with_nested_inputs(dynamic, 32).as_bytes()).unwrap();
        for (header, depth) in [(dynamic, 33), (dynamic, 1_000_000), ("Derive(", 1)] {
            let error =
                parse_drv(derivation_with_nested_inputs(header, depth).as_bytes()).unwrap_err();
            assert!(error.to_string().contains("nest deeper"), "{error}");
        }
    }

    #[test]
    fn an_unknown_derivation_version_is_rejected() {
        let err =
            parse_drv(br#"DrvWithVersion("xp-future",[],[],[],"x86_64-linux","/bin/sh",[],[])"#)
                .unwrap_err();
        assert!(format!("{err:#}").contains("xp-future"), "{err:#}");
    }

    #[test]
    fn rejects_derivation_with_trailing_bytes() {
        let mut drv = EXAMPLE.to_vec();
        drv.extend_from_slice(br#",("extra","x")"#);
        assert!(parse_drv(&drv).is_err());
        assert!(parse_drv(&[EXAMPLE, b")"].concat()).is_err());
    }

    #[test]
    fn rejects_derivation_with_duplicate_output_name() {
        let drv = br#"Derive([("out","/nix/store/abc-hello","",""),("out","/nix/store/def-hello","","")],[],[],"x86_64-linux","/bin/sh",[],[])"#;
        assert!(parse_drv(drv).is_err());
    }

    #[test]
    fn rejects_duplicate_environment_variable_key() {
        let drv = br#"Derive([("out","/nix/store/abc-hello","","")],[],[],"x86_64-linux","/bin/sh",[],[("name","hello"),("name","other")])"#;
        assert!(parse_drv(drv).is_err());
    }

    #[test]
    fn only_the_requested_outputs_of_an_input_are_wanted() {
        let mesa = parse_drv(br#"Derive([("debug","/nix/store/dddddddddddddddddddddddddddddddd-mesa-debug","",""),("drivers","/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-mesa-drivers","",""),("out","/nix/store/oooooooooooooooooooooooooooooooo-mesa","","")],[],[],"x86_64-linux","/bin/sh",[],[])"#).unwrap();

        let requested = ["drivers".to_owned(), "out".to_owned()];

        let wanted: Vec<&str> = mesa.requested_output_paths(&requested).collect();

        assert_eq!(
            wanted,
            vec![
                "/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-mesa-drivers",
                "/nix/store/oooooooooooooooooooooooooooooooo-mesa",
            ]
        );
    }
}
