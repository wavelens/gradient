/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_db::graph::runtime_closure::parse_reference_hash;
use gradient_db::graph::sbom::{
    ClosureDerivation, DerivationName, ReachableDerivationGraph, RootOutput,
};
use gradient_entity::entry_point::License;
use gradient_types::ids::BuildJobId;
use gradient_types::{MCachedPath, StorePathMapper};
use gradient_util::nix_hash::{nix32_decode, normalize_nar_hash, strip_hash_algo};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::store_paths::original_text;

const ROOT_REF: &str = "root";

pub struct SbomInput {
    pub subject: String,
    pub serial: BuildJobId,
    pub commit: Option<String>,
    pub created_at: NaiveDateTime,
    pub roots: Vec<RootOutput>,
    pub reached: HashMap<String, MCachedPath>,
    pub names: HashMap<String, DerivationName>,
    pub runtime_path_hashes: BTreeSet<String>,
    pub graph: ReachableDerivationGraph,
}

#[derive(Default)]
struct Component<'a> {
    hash: String,
    package: String,
    cached: Option<&'a MCachedPath>,
    name: Option<DerivationName>,
    at_runtime: bool,
    inputs_recorded: bool,
    inputs: BTreeSet<String>,
    attributes: BTreeSet<String>,
    licenses: Vec<License>,
}

impl Component<'_> {
    fn bom_ref(&self) -> String {
        format!("{}-{}", self.hash, self.package)
    }

    fn is_known(&self) -> bool {
        self.cached.is_some() || (self.inputs_recorded && !self.at_runtime)
    }
}

pub fn cyclonedx(input: &SbomInput) -> Value {
    let components = components(input);
    let uncached: Vec<String> = components
        .values()
        .filter(|c| !c.is_known())
        .map(Component::bom_ref)
        .collect();

    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "serialNumber": format!("urn:uuid:{}", input.serial),
        "version": 1,
        "metadata": metadata(input, uncached.is_empty()),
        "components": components
            .values()
            .map(component_json)
            .collect::<Vec<_>>(),
        "dependencies": dependencies(input, &components),
        "compositions": [composition(uncached)],
    })
}

pub fn component_hashes(
    roots: &[RootOutput],
    reached: &HashMap<String, MCachedPath>,
) -> Vec<String> {
    let mut hashes: BTreeSet<String> = reached.keys().cloned().collect();
    hashes.extend(roots.iter().map(|root| root.hash.clone()));
    hashes.extend(reached.values().flat_map(references).map(|(hash, _)| hash));
    hashes.into_iter().collect()
}

pub fn with_original_hashes(mut input: SbomInput, mapper: &StorePathMapper) -> SbomInput {
    let original = |text: String| original_text(mapper, text);
    for root in &mut input.roots {
        root.hash = original(std::mem::take(&mut root.hash));
    }
    input.reached = input
        .reached
        .into_values()
        .map(|mut path| {
            path.hash = original(path.hash);
            path.references = path.references.map(|refs| {
                refs.split_whitespace()
                    .map(|token| original(token.to_owned()))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            (path.hash.clone(), path)
        })
        .collect();
    input.names = input
        .names
        .into_iter()
        .map(|(hash, name)| (original(hash), name))
        .collect();
    input.runtime_path_hashes = std::mem::take(&mut input.runtime_path_hashes)
        .into_iter()
        .map(original)
        .collect();
    for derivation in input.graph.derivations.values_mut() {
        derivation.hash = original(std::mem::take(&mut derivation.hash));
        for output in derivation.outputs.values_mut() {
            output.hash = original(std::mem::take(&mut output.hash));
        }
    }
    input
}

fn components(input: &SbomInput) -> BTreeMap<String, Component<'_>> {
    let mut components: BTreeMap<String, Component<'_>> = BTreeMap::new();
    for path in input.reached.values() {
        add(&mut components, &path.hash, &path.package, Some(path));
    }
    for (hash, package) in input.reached.values().flat_map(references) {
        add(&mut components, &hash, &package, None);
    }
    for root in &input.roots {
        add(&mut components, &root.hash, &root.package, None);
    }
    for derivation in input.graph.derivations.values() {
        add_derivation_paths(&mut components, derivation, None);
    }
    add_build_inputs(&mut components, &input.graph);
    for component in components.values_mut() {
        component.at_runtime = input.runtime_path_hashes.contains(&component.hash);
        if component.name.is_none() {
            component.name = input.names.get(&component.hash).cloned();
        }
    }

    for root in &input.roots {
        let component = components.get_mut(&root.hash).expect("added above");
        component.attributes.extend(root.attr.clone());
        for license in &root.licenses.0 {
            if !component.licenses.contains(license) {
                component.licenses.push(license.clone());
            }
        }
    }
    components
}

fn add<'a, 'm>(
    components: &'m mut BTreeMap<String, Component<'a>>,
    hash: &str,
    package: &str,
    cached: Option<&'a MCachedPath>,
) -> &'m mut Component<'a> {
    components
        .entry(hash.to_owned())
        .or_insert_with(|| Component {
            hash: hash.to_owned(),
            package: package.to_owned(),
            cached,
            ..Component::default()
        })
}

fn derivation_paths(
    derivation: &ClosureDerivation,
    wanted: Option<&[String]>,
) -> Vec<(String, String)> {
    let names: Vec<&String> = match wanted {
        Some(wanted) => wanted.iter().collect(),
        None => derivation.outputs.keys().collect(),
    };
    let mut paths: Vec<(String, String)> = names
        .iter()
        .filter_map(|name| derivation.outputs.get(*name))
        .map(|output| (output.hash.clone(), output.package.clone()))
        .collect();
    if paths.is_empty() || paths.len() < names.len() {
        paths.push((derivation.hash.clone(), format!("{}.drv", derivation.name)));
    }
    paths
}

fn add_derivation_paths(
    components: &mut BTreeMap<String, Component<'_>>,
    derivation: &ClosureDerivation,
    wanted: Option<&[String]>,
) -> Vec<String> {
    let paths = derivation_paths(derivation, wanted);
    for (hash, package) in &paths {
        let component = add(components, hash, package, None);
        component.inputs_recorded |= derivation.inputs_recorded;
        component.name.get_or_insert_with(|| DerivationName {
            name: derivation.name.clone(),
            pname: derivation.pname.clone(),
        });
    }
    paths.into_iter().map(|(hash, _)| hash).collect()
}

fn add_build_inputs(
    components: &mut BTreeMap<String, Component<'_>>,
    graph: &ReachableDerivationGraph,
) {
    for edge in &graph.dependencies {
        let (Some(derivation), Some(dependency)) = (
            graph.derivations.get(&edge.derivation),
            graph.derivations.get(&edge.dependency),
        ) else {
            continue;
        };
        let inputs = add_derivation_paths(components, dependency, edge.outputs.as_deref());
        for (hash, _) in derivation_paths(derivation, None) {
            if let Some(component) = components.get_mut(&hash) {
                component.inputs.extend(inputs.iter().cloned());
            }
        }
    }
}

fn references(path: &MCachedPath) -> Vec<(String, String)> {
    path.references
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|token| {
            let hash = parse_reference_hash(token)?;
            let base = token.rsplit('/').next().unwrap_or(token);
            let package = base.strip_prefix(&format!("{hash}-"))?.to_owned();
            (hash != path.hash).then_some((hash, package))
        })
        .collect()
}

fn metadata(input: &SbomInput, complete: bool) -> Value {
    let mut subject = json!({
        "type": "application",
        "bom-ref": ROOT_REF,
        "name": input.subject,
    });
    if let Some(commit) = &input.commit {
        subject["version"] = json!(commit);
    }

    json!({
        "timestamp": input.created_at.and_utc().to_rfc3339(),
        "tools": { "components": [{
            "type": "application",
            "name": "gradient",
            "version": env!("CARGO_PKG_VERSION"),
        }]},
        "component": subject,
        "properties": [{ "name": "gradient:complete", "value": complete.to_string() }],
    })
}

fn component_json(component: &Component<'_>) -> Value {
    let name = component.name.as_ref();
    let pname = name.and_then(|n| n.pname.clone());
    let version = name.zip(pname.as_deref()).and_then(|(n, pname)| {
        n.name
            .strip_prefix(pname)
            .and_then(|rest| rest.strip_prefix('-'))
            .filter(|rest| !rest.is_empty())
            .map(str::to_owned)
    });

    let mut value = json!({
        "type": "library",
        "bom-ref": component.bom_ref(),
        "name": pname.clone().unwrap_or_else(|| component.package.clone()),
        "properties": properties(component),
    });
    if let Some(version) = &version {
        value["version"] = json!(version);
    }
    value["scope"] = json!(if component.at_runtime {
        "required"
    } else {
        "excluded"
    });
    if let Some(pname) = &pname {
        value["purl"] = json!(match &version {
            Some(version) => format!("pkg:nix/{pname}@{version}"),
            None => format!("pkg:nix/{pname}"),
        });
    }
    if let Some(hex) = component.cached.and_then(nar_hash_hex) {
        value["hashes"] = json!([{ "alg": "SHA-256", "content": hex }]);
    }
    if !component.licenses.is_empty() {
        value["licenses"] = component.licenses.iter().map(license_json).collect();
    }
    value
}

fn properties(component: &Component<'_>) -> Vec<Value> {
    let property = |name: &str, value: String| json!({ "name": name, "value": value });
    let mut properties = vec![property(
        "nix:store_path",
        format!("/nix/store/{}", component.bom_ref()),
    )];
    if let Some(size) = component.cached.map(|c| c.nar_size) {
        properties.push(property("nix:nar_size", size.to_string()));
    }
    properties.extend(
        component
            .attributes
            .iter()
            .map(|attr| property("nix:attribute", attr.clone())),
    );
    properties
}

fn nar_hash_hex(path: &MCachedPath) -> Option<String> {
    let normalized = normalize_nar_hash(&path.nar_hash);
    if !normalized.starts_with("sha256:") {
        return None;
    }
    let bytes = nix32_decode(strip_hash_algo(&normalized))?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn license_json(license: &License) -> Value {
    match license {
        License::Spdx { id } => json!({ "license": { "id": id } }),
        License::Name { name } => json!({ "license": { "name": name } }),
    }
}

fn dependencies(input: &SbomInput, components: &BTreeMap<String, Component<'_>>) -> Vec<Value> {
    let bom_ref = |hash: &str| components.get(hash).map(Component::bom_ref);
    let roots: BTreeSet<String> = input
        .roots
        .iter()
        .filter_map(|root| bom_ref(&root.hash))
        .collect();

    let mut dependencies = vec![json!({ "ref": ROOT_REF, "dependsOn": roots })];
    dependencies.extend(
        components
            .values()
            .filter(|c| c.is_known())
            .map(|component| {
                let runtime = component.cached.map(references).unwrap_or_default();
                let depends_on: BTreeSet<String> = runtime
                    .into_iter()
                    .map(|(hash, _)| hash)
                    .chain(component.inputs.iter().cloned())
                    .filter(|hash| *hash != component.hash)
                    .filter_map(|hash| bom_ref(&hash))
                    .collect();
                json!({ "ref": component.bom_ref(), "dependsOn": depends_on })
            }),
    );
    dependencies
}

fn composition(uncached: Vec<String>) -> Value {
    if uncached.is_empty() {
        json!({ "aggregate": "complete", "dependencies": [ROOT_REF] })
    } else {
        json!({ "aggregate": "incomplete", "dependencies": uncached })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::graph::sbom::{DerivationDependency, OutputPath};
    use gradient_entity::entry_point::Licenses;
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
    use gradient_types::CacheId;
    use gradient_types::ids::DerivationId;
    use std::sync::Arc;

    const HELLO: &str = EXAMPLE_STORED_HASH;
    const GLIBC: &str = "1123456789abcdfghijklmnpqrsvwxyz";
    const ZLIB: &str = "2123456789abcdfghijklmnpqrsvwxyz";
    const GCC: &str = "3123456789abcdfghijklmnpqrsvwxyz";
    const HELLO_DRV: &str = "4123456789abcdfghijklmnpqrsvwxyz";
    const GCC_DRV: &str = "5123456789abcdfghijklmnpqrsvwxyz";

    fn cached(hash: &str, package: &str, references: &[String]) -> MCachedPath {
        MCachedPath {
            hash: hash.into(),
            nar_object_storage_key: hash.into(),
            package: package.into(),
            nar_hash: format!("sha256:{}", "0".repeat(52)),
            nar_size: 4096,
            references: Some(references.join(" ")),
            ..Default::default()
        }
    }

    fn named(name: &str, pname: &str) -> DerivationName {
        DerivationName {
            name: name.into(),
            pname: Some(pname.into()),
        }
    }

    fn hello_output() -> RootOutput {
        RootOutput {
            attr: Some("packages.x86_64-linux.hello".into()),
            licenses: Licenses(vec![License::Spdx {
                id: "GPL-3.0-or-later".into(),
            }]),
            hash: HELLO.into(),
            package: "hello-2.12.1".into(),
        }
    }

    fn input(reached: Vec<MCachedPath>) -> SbomInput {
        let roots = vec![hello_output()];
        let reached: HashMap<String, MCachedPath> =
            reached.into_iter().map(|p| (p.hash.clone(), p)).collect();
        SbomInput {
            subject: "hello-2.12.1".into(),
            serial: BuildJobId::now_v7(),
            commit: Some("abc".into()),
            created_at: gradient_types::now(),
            runtime_path_hashes: component_hashes(&roots, &reached).into_iter().collect(),
            roots,
            reached,
            names: HashMap::from([
                (HELLO.to_owned(), named("hello-2.12.1", "hello")),
                (GLIBC.to_owned(), named("glibc-2.40", "glibc")),
            ]),
            graph: ReachableDerivationGraph::default(),
        }
    }

    fn derivation(
        hash: &str,
        name: &str,
        inputs_recorded: bool,
        out: Option<&str>,
    ) -> ClosureDerivation {
        ClosureDerivation {
            hash: hash.into(),
            name: name.into(),
            pname: name.split('-').next().map(str::to_owned),
            inputs_recorded,
            outputs: out
                .map(|out| {
                    (
                        "out".to_owned(),
                        OutputPath {
                            hash: out.into(),
                            package: name.into(),
                        },
                    )
                })
                .into_iter()
                .collect(),
        }
    }

    fn hello_built_with(compiler: ClosureDerivation) -> SbomInput {
        hello_from_cache_built_with(vec![cached(HELLO, "hello-2.12.1", &[])], compiler)
    }

    fn hello_from_cache_built_with(
        reached: Vec<MCachedPath>,
        compiler: ClosureDerivation,
    ) -> SbomInput {
        let hello = DerivationId::now_v7();
        let gcc = DerivationId::now_v7();
        let mut input = input(reached);
        input.graph = ReachableDerivationGraph {
            derivations: HashMap::from([
                (
                    hello,
                    derivation(HELLO_DRV, "hello-2.12.1", true, Some(HELLO)),
                ),
                (gcc, compiler),
            ]),
            dependencies: vec![DerivationDependency {
                derivation: hello,
                dependency: gcc,
                outputs: Some(vec!["out".into()]),
            }],
        };
        input
    }

    fn hello_with_zlib() -> SbomInput {
        input(vec![
            cached(
                HELLO,
                "hello-2.12.1",
                &[
                    format!("{HELLO}-hello-2.12.1"),
                    format!("{GLIBC}-glibc-2.40"),
                    format!("{ZLIB}-zlib-1.3"),
                ],
            ),
            cached(GLIBC, "glibc-2.40", &[]),
        ])
    }

    fn component<'a>(doc: &'a Value, bom_ref: &str) -> &'a Value {
        doc["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["bom-ref"] == bom_ref)
            .unwrap_or_else(|| panic!("no component {bom_ref} in {doc}"))
    }

    fn dependency<'a>(doc: &'a Value, bom_ref: &str) -> Option<&'a Value> {
        doc["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["ref"] == bom_ref)
    }

    fn depends_on(doc: &Value, bom_ref: &str) -> Value {
        dependency(doc, bom_ref).unwrap()["dependsOn"].clone()
    }

    #[test]
    fn an_entry_point_carries_its_version_purl_and_license() {
        let doc = cyclonedx(&hello_with_zlib());
        let hello = component(&doc, &format!("{HELLO}-hello-2.12.1"));

        assert_eq!(hello["name"], "hello");
        assert_eq!(hello["version"], "2.12.1");
        assert_eq!(hello["purl"], "pkg:nix/hello@2.12.1");
        assert_eq!(
            hello["licenses"],
            json!([{ "license": { "id": "GPL-3.0-or-later" } }])
        );
        assert_eq!(hello["hashes"][0]["content"], "0".repeat(64));
    }

    #[test]
    fn a_build_outside_the_entry_points_is_the_root_without_a_license() {
        let mut input = input(vec![cached(HELLO, "hello-2.12.1", &[])]);
        input.roots[0].attr = None;
        input.roots[0].licenses = Licenses::default();
        let doc = cyclonedx(&input);
        let hello_ref = format!("{HELLO}-hello-2.12.1");
        let hello = component(&doc, &hello_ref);

        assert!(hello.get("licenses").is_none(), "{hello}");
        assert!(
            !hello["properties"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "nix:attribute"),
            "{hello}"
        );
        assert_eq!(depends_on(&doc, ROOT_REF), json!([hello_ref]));
        assert_eq!(doc["metadata"]["component"]["name"], "hello-2.12.1");
    }

    #[test]
    fn a_dependency_has_no_license() {
        let doc = cyclonedx(&hello_with_zlib());

        assert!(
            component(&doc, &format!("{GLIBC}-glibc-2.40"))
                .get("licenses")
                .is_none()
        );
    }

    #[test]
    fn references_become_dependencies_without_the_path_itself() {
        let doc = cyclonedx(&hello_with_zlib());

        assert_eq!(
            depends_on(&doc, &format!("{HELLO}-hello-2.12.1")),
            json!([format!("{GLIBC}-glibc-2.40"), format!("{ZLIB}-zlib-1.3")])
        );
        assert_eq!(
            depends_on(&doc, ROOT_REF),
            json!([format!("{HELLO}-hello-2.12.1")])
        );
    }

    #[test]
    fn an_uncached_reference_is_a_bare_component_that_marks_the_document_incomplete() {
        let doc = cyclonedx(&hello_with_zlib());
        let zlib_ref = format!("{ZLIB}-zlib-1.3");
        let zlib = component(&doc, &zlib_ref);

        assert!(zlib.get("hashes").is_none());
        assert!(dependency(&doc, &zlib_ref).is_none(), "{doc}");
        assert_eq!(doc["compositions"][0]["aggregate"], "incomplete");
        assert_eq!(doc["compositions"][0]["dependencies"], json!([zlib_ref]));
        assert_eq!(doc["metadata"]["properties"][0]["value"], "false");
    }

    #[test]
    fn a_fully_cached_closure_is_complete() {
        let doc = cyclonedx(&input(vec![cached(HELLO, "hello-2.12.1", &[])]));

        assert_eq!(doc["compositions"][0]["aggregate"], "complete");
        assert_eq!(doc["metadata"]["properties"][0]["value"], "true");
    }

    #[test]
    fn an_uncached_entry_point_output_is_still_listed() {
        let doc = cyclonedx(&input(vec![]));
        let hello = component(&doc, &format!("{HELLO}-hello-2.12.1"));

        assert_eq!(hello["licenses"][0]["license"]["id"], "GPL-3.0-or-later");
        assert_eq!(doc["compositions"][0]["aggregate"], "incomplete");
    }

    #[test]
    fn a_build_input_is_an_excluded_dependency_of_the_output() {
        let doc = cyclonedx(&hello_built_with(derivation(
            GCC_DRV,
            "gcc-14.2.0",
            true,
            Some(GCC),
        )));
        let gcc_ref = format!("{GCC}-gcc-14.2.0");
        let gcc = component(&doc, &gcc_ref);

        assert_eq!(gcc["scope"], "excluded");
        assert_eq!(gcc["purl"], "pkg:nix/gcc@14.2.0");
        assert!(gcc.get("hashes").is_none(), "{gcc}");
        assert_eq!(
            component(&doc, &format!("{HELLO}-hello-2.12.1"))["scope"],
            "required"
        );
        assert_eq!(
            depends_on(&doc, &format!("{HELLO}-hello-2.12.1")),
            json!([gcc_ref])
        );
        assert_eq!(doc["compositions"][0]["aggregate"], "complete");
    }

    #[test]
    fn a_skipped_derivation_is_listed_by_its_drv_path_and_marks_the_document_incomplete() {
        let doc = cyclonedx(&hello_built_with(derivation(
            GCC_DRV,
            "gcc-14.2.0",
            false,
            None,
        )));
        let drv_ref = format!("{GCC_DRV}-gcc-14.2.0.drv");

        assert_eq!(component(&doc, &drv_ref)["scope"], "excluded");
        assert!(dependency(&doc, &drv_ref).is_none(), "{doc}");
        assert_eq!(
            depends_on(&doc, &format!("{HELLO}-hello-2.12.1")),
            json!([drv_ref])
        );
        assert_eq!(doc["compositions"][0]["aggregate"], "incomplete");
        assert_eq!(doc["compositions"][0]["dependencies"], json!([drv_ref]));
    }

    #[test]
    fn a_recorded_but_uncached_runtime_path_marks_the_document_incomplete() {
        let doc = cyclonedx(&hello_from_cache_built_with(
            vec![],
            derivation(GCC_DRV, "gcc-14.2.0", true, Some(GCC)),
        ));
        let hello_ref = format!("{HELLO}-hello-2.12.1");

        assert_eq!(doc["compositions"][0]["aggregate"], "incomplete");
        assert_eq!(doc["compositions"][0]["dependencies"], json!([hello_ref]));
    }

    #[test]
    fn a_wanted_output_without_a_path_falls_back_to_the_drv() {
        let mut compiler = derivation(GCC_DRV, "gcc-14.2.0", true, Some(GCC));
        compiler.outputs.insert(
            "lib".into(),
            OutputPath {
                hash: GCC.into(),
                package: "gcc-14.2.0".into(),
            },
        );
        compiler.outputs.remove("out");
        let doc = cyclonedx(&hello_built_with(compiler));
        let drv_ref = format!("{GCC_DRV}-gcc-14.2.0.drv");

        assert_eq!(
            depends_on(&doc, &format!("{HELLO}-hello-2.12.1")),
            json!([drv_ref])
        );
        assert_eq!(component(&doc, &drv_ref)["scope"], "excluded");
    }

    #[test]
    fn stored_hashes_are_replaced_by_the_original_ones() {
        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());
        let doc = cyclonedx(&with_original_hashes(hello_with_zlib(), &mapper));
        let text = doc.to_string();

        assert!(!text.contains(EXAMPLE_STORED_HASH), "{text}");
        assert!(text.contains(EXAMPLE_ORIGINAL_HASH), "{text}");
    }
}
