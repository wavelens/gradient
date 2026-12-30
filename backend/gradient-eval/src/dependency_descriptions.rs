/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use anyhow::Result;
use nix_bindings::{EvalState, Value};
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::ipc::{DependencyDescriptionQuery, DerivationMetaReport};
use crate::strip_nix_store_prefix;
use crate::wildcard_walk::parse_pattern;

const DERIVATION_DESCRIPTIONS_NIX_EXPRESSION: &str = concat!(
    "flake: query: (",
    include_str!("dependency_descriptions.nix"),
    ") ({ inherit flake; } // builtins.fromJSON query)"
);

#[derive(Debug, Default)]
pub struct FailedDerivationSummary {
    pub count: usize,
    pub first_error: Option<String>,
    pub broken_dependency_drv_paths: Vec<String>,
}

impl FailedDerivationSummary {
    fn record(&mut self, error: impl std::fmt::Display) {
        self.count += 1;
        self.first_error.get_or_insert_with(|| error.to_string());
    }
}

pub(crate) fn describe_dependencies(
    state: &EvalState,
    flake: &Value<'_>,
    query: &DependencyDescriptionQuery,
) -> Result<(Vec<DerivationMetaReport>, FailedDerivationSummary)> {
    let attribute_paths: Vec<Vec<String>> = query
        .attribute_paths
        .iter()
        .map(|path| parse_pattern(path).1)
        .collect();
    let query = json!({ "attributePaths": attribute_paths, "packages": query.packages });
    let descriptions = state
        .eval_from_string(DERIVATION_DESCRIPTIONS_NIX_EXPRESSION, "/")?
        .call(flake)?
        .call(&state.make_string(&query.to_string())?)?;
    let mut failed = FailedDerivationSummary::default();
    let derivations = request_derivations_with_computable_path(
        &descriptions.get_attr("derivations_by_request")?,
        &mut failed,
    );
    let describe = descriptions.get_attr("describe_with_dependencies")?;

    let mut reports = Vec::new();
    let mut described = HashSet::new();
    describe_derivations(state, &describe, &derivations, &mut failed, &mut |row| {
        if let Ok(drv_path) = read_string_attribute_without_building(row, "drv_path")
            && described.insert(drv_path.clone())
        {
            reports.push(nix_row_to_report(row, &drv_path));
        }
    });
    Ok((reports, failed))
}

fn request_derivations_with_computable_path<'a>(
    derivations_by_request: &Value<'a>,
    failed: &mut FailedDerivationSummary,
) -> Vec<Value<'a>> {
    let mut derivations = Vec::new();
    for request in list_elements(derivations_by_request) {
        let requested = match request {
            Ok(requested) => requested,
            Err(error) => {
                failed.record(error);
                continue;
            }
        };
        for derivation in list_elements(&requested) {
            let checked = derivation.and_then(|derivation| {
                read_string_attribute_without_building(&derivation, "drvPath")?;
                Ok(derivation)
            });
            match checked {
                Ok(derivation) => derivations.push(derivation),
                Err(error) => failed.record(error),
            }
        }
    }
    derivations
}

fn describe_derivations(
    state: &EvalState,
    describe: &Value<'_>,
    derivations: &[Value<'_>],
    failed: &mut FailedDerivationSummary,
    found: &mut dyn FnMut(&Value<'_>),
) {
    if derivations.is_empty() {
        return;
    }
    let described = state
        .make_list(&derivations.iter().collect::<Vec<_>>())
        .and_then(|derivations| describe.call(&derivations));
    match described {
        Ok(rows) => list_elements(&rows).for_each(|row| match row {
            Ok(row) => found(&row),
            Err(error) => failed.record(error),
        }),
        Err(error) if derivations.len() == 1 => {
            failed.record(error);
            if let Ok(drv_path) = read_string_attribute_without_building(&derivations[0], "drvPath")
            {
                failed.broken_dependency_drv_paths.push(drv_path);
            }
        }
        // One derivation that fails to evaluate breaks the whole call. Split the list in half to find it. Every other row stays.
        Err(_) => {
            let (first, second) = derivations.split_at(derivations.len() / 2);
            describe_derivations(state, describe, first, failed, found);
            describe_derivations(state, describe, second, failed, found);
        }
    }
}

fn nix_row_to_report(row: &Value<'_>, drv_path: &str) -> DerivationMetaReport {
    DerivationMetaReport {
        drv_path: strip_nix_store_prefix(drv_path),
        license_json: read_json_attribute(row, "license_json")
            .filter(|license: &serde_json::Value| {
                license.is_string() || license.is_array() || license.is_object()
            })
            .map(|license| license.to_string()),
        homepage: read_json_attribute(row, "homepage"),
        source_urls: read_json_attribute(row, "source_urls")
            .or_else(|| read_json_attribute(row, "source_urls_without_mirrors"))
            .unwrap_or_default(),
        cpe: read_json_attribute(row, "cpe"),
        purls: read_json_attribute(row, "purls").unwrap_or_default(),
        pname: read_json_attribute(row, "pname"),
        src_path: read_json_attribute(row, "src_path"),
        nixpkgs_source_store_path: read_json_attribute(row, "nixpkgs_source_store_path"),
    }
}

fn read_json_attribute<T: DeserializeOwned>(row: &Value<'_>, name: &str) -> Option<T> {
    let json = read_string_attribute_without_building(row, name).ok()?;
    serde_json::from_str(&json).ok()
}

fn read_string_attribute_without_building(
    attributes: &Value<'_>,
    name: &str,
) -> nix_bindings::Result<String> {
    attributes.get_attr_lazy(name)?.as_raw_string()
}

fn list_elements<'a>(list: &Value<'a>) -> impl Iterator<Item = nix_bindings::Result<Value<'a>>> {
    (0..list.list_len().unwrap_or(0)).map(|index| {
        let mut element = list.list_get_lazy(index)?;
        element.force()?;
        Ok(element)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::NixpkgsPackageQuery;
    use crate::nix_eval::{EvalMode, NixEvaluator};

    const X86: &str = "x86_64-linux";
    const MIT: &str = r#"{"spdxId":"MIT"}"#;

    fn described(paths: &[&str], packages: &[(&str, &[&str])]) -> Vec<DerivationMetaReport> {
        described_with_failures(paths, packages).0
    }

    fn described_with_failures(
        paths: &[&str],
        packages: &[(&str, &[&str])],
    ) -> (Vec<DerivationMetaReport>, FailedDerivationSummary) {
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/descriptions");
        let walker = evaluator.walker(&format!("path:{fixture}"), &[]).unwrap();
        walker
            .describe_dependencies(&DependencyDescriptionQuery {
                attribute_paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                packages: packages
                    .iter()
                    .map(|(system, names)| NixpkgsPackageQuery {
                        system: (*system).to_owned(),
                        names: names.iter().map(|name| (*name).to_owned()).collect(),
                    })
                    .collect(),
            })
            .unwrap()
    }

    fn derivation_names(rows: &[DerivationMetaReport]) -> Vec<&str> {
        let mut names: Vec<&str> = rows.iter().map(derivation_name).collect();
        names.sort_unstable();
        names
    }

    fn derivation_name(row: &DerivationMetaReport) -> &str {
        let file_name = row.drv_path.rsplit('/').next().unwrap();
        file_name
            .strip_suffix(".drv")
            .and_then(|name| name.split_once('-'))
            .unwrap()
            .1
    }

    fn is_source_store_path(path: &str) -> bool {
        path.starts_with('/')
            && path
                .rsplit('/')
                .next()
                .and_then(|file_name| file_name.strip_suffix("-source"))
                .is_some_and(|hash| hash.len() == 32)
    }

    fn row<'a>(rows: &'a [DerivationMetaReport], name: &str) -> &'a DerivationMetaReport {
        rows.iter()
            .find(|row| derivation_name(row) == name)
            .unwrap_or_else(|| panic!("no row for {name}: {rows:?}"))
    }

    #[test]
    fn a_dependency_in_a_list_attribute_is_described() {
        let rows = described(&["packages.x86_64-linux.app"], &[]);

        assert_eq!(derivation_names(&rows), ["app", "lib"]);
        let lib = row(&rows, "lib");
        assert_eq!(
            *lib,
            DerivationMetaReport {
                drv_path: lib.drv_path.clone(),
                license_json: Some(r#"[{"spdxId":"MIT"},{"spdxId":"Apache-2.0"}]"#.into()),
                homepage: Some("https://example.com/lib".into()),
                source_urls: vec!["https://example.com/lib.tar.gz".into()],
                cpe: Some("cpe:2.3:a:example:lib:1.0:*:*:*:*:*:*:*".into()),
                purls: vec!["pkg:generic/lib@1.0".into()],
                ..Default::default()
            }
        );
        let app = row(&rows, "app");
        assert_eq!(
            *app,
            DerivationMetaReport {
                drv_path: app.drv_path.clone(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn reports_source_package_name_and_store_path() {
        let rows = described(&[], &[(X86, &["packageWithDerivationSource"])]);

        let package = row(&rows, "packageWithDerivationSource-1.0");
        assert_eq!(
            package.pname.as_deref(),
            Some("packageWithDerivationSource")
        );
        let source = package.src_path.as_deref().expect("a source path");
        assert!(is_source_store_path(source), "{source}");
        assert_eq!(row(&rows, "source").src_path, None);
    }

    #[test]
    fn reports_the_nixpkgs_source_of_packages_built_with_its_stdenv() {
        let rows = described(&["packages.x86_64-linux.stdenvUser"], &[]);

        let source = |name| row(&rows, name).nixpkgs_source_store_path.as_deref();
        let nixpkgs = source("nixpkgsPackage").expect("a source path");
        assert!(is_source_store_path(nixpkgs), "{nixpkgs}");
        assert_eq!(source("otherStdenvPackage"), None);
        assert_eq!(source("stdenvTextPackage"), None);
        assert_eq!(source("stdenvUser"), None);
    }

    #[test]
    fn mirror_addresses_become_the_first_https_address_of_the_nixpkgs_list() {
        let rows = described(&["packages.x86_64-linux.stdenvUser"], &[]);

        assert_eq!(
            row(&rows, "nixpkgsPackage").source_urls,
            [
                "https://example.com/package.tar.gz",
                "https://first.example.com/files/folder/package.tar.gz",
                "https://slash.example.com/files/package.tar.gz",
            ]
        );
    }

    #[test]
    fn an_unusable_list_of_mirrors_keeps_the_addresses_without_a_mirror() {
        let rows = described(&["packages.x86_64-linux.stdenvUser"], &[]);

        let package = row(&rows, "brokenMirrorPackage");
        assert_eq!(package.source_urls, ["https://example.com/package.tar.gz"]);
    }

    #[test]
    fn a_dependency_used_only_in_a_string_is_found_by_its_name() {
        let path = ["packages.x86_64-linux.scriptUser"];

        assert_eq!(derivation_names(&described(&path, &[])), ["scriptUser"]);
        let rows = described(&path, &[(X86, &["tool"])]);
        assert_eq!(derivation_names(&rows), ["scriptUser", "tool"]);
        assert_eq!(row(&rows, "tool").license_json.as_deref(), Some(MIT));
    }

    #[test]
    fn packages_of_two_systems_are_found() {
        let rows = described(&[], &[(X86, &["tool"]), ("aarch64-linux", &["tool"])]);

        assert_eq!(derivation_names(&rows), ["tool", "tool"]);
        assert_ne!(rows[0].drv_path, rows[1].drv_path);
    }

    #[test]
    fn a_dependency_of_two_requested_packages_has_one_row() {
        let rows = described(
            &["packages.x86_64-linux.app", "packages.x86_64-linux.app"],
            &[(X86, &["libraryUser", "tool"])],
        );

        assert_eq!(
            derivation_names(&rows),
            ["app", "lib", "libraryUser", "tool"]
        );
    }

    #[test]
    fn broken_meta_loses_only_the_broken_value() {
        for rows in [
            described(&["packages.x86_64-linux.brokenMetaUser"], &[]),
            described(&[], &[(X86, &["brokenHomepage", "brokenMeta"])]),
        ] {
            let broken_homepage = row(&rows, "brokenHomepage");
            assert_eq!(broken_homepage.homepage, None);
            assert_eq!(broken_homepage.license_json.as_deref(), Some(MIT));

            let broken_meta = row(&rows, "brokenMeta");
            assert_eq!(
                *broken_meta,
                DerivationMetaReport {
                    drv_path: broken_meta.drv_path.clone(),
                    source_urls: vec!["https://example.com/brokenMeta.tar.gz".into()],
                    ..Default::default()
                }
            );
        }
    }

    #[test]
    fn a_value_of_the_wrong_type_is_left_out() {
        let rows = described(&[], &[(X86, &["wrongTypes"])]);

        assert_eq!(
            rows,
            [DerivationMetaReport {
                drv_path: rows[0].drv_path.clone(),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn a_broken_package_of_that_name_is_skipped() {
        let rows = described(
            &["packages.x86_64-linux.app"],
            &[(X86, &["missing", "typeError", "badDrv", "tool"])],
        );

        assert_eq!(derivation_names(&rows), ["app", "lib", "tool"]);
    }

    #[test]
    fn an_input_with_broken_legacy_packages_is_skipped() {
        let rows = described(&[], &[(X86, &["tool"])]);

        assert_eq!(derivation_names(&rows), ["tool"]);
    }

    #[test]
    fn a_dependency_with_a_broken_drv_path_loses_only_its_request() {
        let rows = described(
            &[
                "packages.x86_64-linux.badDrvUser",
                "packages.x86_64-linux.app",
            ],
            &[],
        );

        assert_eq!(derivation_names(&rows), ["app", "lib"]);
    }

    #[test]
    fn failed_requested_derivations_are_counted_with_the_first_error() {
        let (rows, failed) = described_with_failures(
            &[
                "packages.x86_64-linux.badDrvUser",
                "packages.x86_64-linux.app",
            ],
            &[(X86, &["typeError", "missing"])],
        );

        assert_eq!(derivation_names(&rows), ["app", "lib"]);
        assert_eq!(failed.count, 4);
        let first_error = failed.first_error.as_deref().unwrap();
        assert!(first_error.contains("string"), "{first_error}");
        let [drv_path] = &failed.broken_dependency_drv_paths[..] else {
            panic!("{failed:?}");
        };
        assert!(drv_path.ends_with("-badDrvUser.drv"), "{drv_path}");
    }

    #[test]
    fn a_throwing_license_does_not_lose_the_row() {
        let rows = described(&[], &[(X86, &["throwingLicense"])]);

        let throwing = row(&rows, "throwingLicense");
        assert_eq!(throwing.license_json, None);
        assert_eq!(throwing.homepage.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn an_unknown_attribute_path_gives_no_rows_and_no_error() {
        let paths = ["packages.x86_64-linux.unknown", "unknown.attribute"];

        assert_eq!(described(&paths, &[]), []);
    }

    #[test]
    fn a_nixos_configuration_is_described() {
        let rows = described(
            &[
                "nixosConfigurations.box.config.system.build.toplevel",
                r#"nixosConfigurations."box.example.com".config.system.build.toplevel"#,
            ],
            &[],
        );

        assert_eq!(
            derivation_names(&rows),
            ["lib", "nixos-system-box", "nixos-system-example"]
        );
    }

    #[test]
    fn a_flake_that_does_not_load_is_an_error() {
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/descriptions/failing-flake"
        );
        let walker = evaluator.walker(&format!("path:{fixture}"), &[]).unwrap();

        let error = walker
            .describe_dependencies(&DependencyDescriptionQuery::default())
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("This flake does not load."),
            "{error:#}"
        );
    }
}
