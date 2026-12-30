/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use nix_bindings::eval_cache::AttrCursor;
use nix_bindings::{EvalState, Value, ValueType};

use crate::ipc::License;

const MAX_NESTING_DEPTH: usize = 16;

pub fn licenses_of(cursor: &AttrCursor, state: &EvalState) -> Vec<License> {
    read_licenses(cursor, state).unwrap_or_else(|e| {
        tracing::debug!(error = %e, "unreadable meta.license");
        Vec::new()
    })
}

pub fn from_fields(spdx_id: Option<String>, short_name: Option<String>) -> Option<License> {
    match (spdx_id, short_name) {
        (Some(id), _) => Some(License::Spdx { id }),
        (None, Some(name)) => Some(License::Name { name }),
        (None, None) => None,
    }
}

fn read_licenses(cursor: &AttrCursor, state: &EvalState) -> Result<Vec<License>> {
    let Some(license) = cursor
        .maybe_get_attr("meta")?
        .map(|meta| meta.maybe_get_attr("license"))
        .transpose()?
        .flatten()
    else {
        return Ok(Vec::new());
    };

    // The eval cache stores the children of an attrset only and a string read
    // on a cached attrset forces the whole flake again.
    if let Ok(Some(found)) = cached_fields(&license) {
        return Ok(vec![found]);
    }

    if let Ok(name) = license.string() {
        return Ok(vec![License::Name { name }]);
    }

    Ok(from_value(&license.value(state)?, MAX_NESTING_DEPTH))
}

fn cached_fields(license: &AttrCursor) -> Result<Option<License>> {
    let field = |name: &str| -> Result<Option<String>> {
        license
            .maybe_get_attr(name)?
            .map(|c| c.string())
            .transpose()
            .map_err(Into::into)
    };
    Ok(from_fields(field("spdxId")?, field("shortName")?))
}

fn from_value(value: &Value<'_>, remaining_depth: usize) -> Vec<License> {
    let Some(remaining_depth) = remaining_depth.checked_sub(1) else {
        return Vec::new();
    };

    match value.value_type() {
        ValueType::List => value
            .list_iter()
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|element| from_value(&element, remaining_depth))
            .collect(),
        ValueType::String => value
            .as_string()
            .map(|name| License::Name { name })
            .into_iter()
            .collect(),
        ValueType::Attrs => {
            let field = |name: &str| {
                value
                    .has_attr(name)
                    .ok()
                    .filter(|present| *present)
                    .and_then(|_| value.get_attr(name).ok())
            };
            if let Some(parts) = field("licenses").or_else(|| field("license")) {
                return from_value(&parts, remaining_depth);
            }

            let text = |name: &str| field(name).and_then(|v| v.as_string().ok());
            from_fields(text("spdxId"), text("shortName"))
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix_eval::{EvalMode, NixEvaluator};

    #[test]
    fn spdx_id_wins_over_short_name() {
        assert_eq!(
            from_fields(Some("MIT".into()), Some("mit".into())),
            Some(License::Spdx { id: "MIT".into() })
        );
    }

    #[test]
    fn short_name_without_spdx_id_is_a_name() {
        assert_eq!(
            from_fields(None, Some("unfree".into())),
            Some(License::Name {
                name: "unfree".into()
            })
        );
    }

    #[test]
    fn no_fields_is_no_license() {
        assert_eq!(from_fields(None, None), None);
    }

    fn licenses_of_flake(name: &str, license: &str) -> Vec<Vec<License>> {
        let flake = std::env::temp_dir().join(format!(
            "gradient-eval-license-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&flake).unwrap();
        std::fs::write(
            flake.join("flake.nix"),
            format!(
                r#"{{
                  outputs = _: let
                    mit = {{ licenseType = "simple"; spdxId = "MIT"; shortName = "mit"; }};
                    unlicense = {{ licenseType = "simple"; spdxId = "Unlicense"; }};
                    AND = licenses: {{ licenseType = "compound"; operator = "AND"; inherit licenses; }};
                    OR = licenses: {{ licenseType = "compound"; operator = "OR"; inherit licenses; }};
                    WITH = license: exception: {{ licenseType = "exception"; operator = "WITH"; inherit license exception; }};
                    itself = OR [ mit itself ];
                  in {{
                    package = derivation {{ name = "x"; system = "x86_64-linux"; builder = "/bin/sh"; }}
                      // {{ meta.license = {license}; }};
                  }};
                }}"#
            ),
        )
        .unwrap();
        let read = |_| {
            NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None)?
                .walker(&format!("path:{}", flake.display()), &[])?
                .resolve("package", None)
        };
        let without_and_with_eval_cache: Vec<_> = (0..2).map(read).collect();
        std::fs::remove_dir_all(&flake).unwrap();
        without_and_with_eval_cache
            .into_iter()
            .map(|resolved| resolved.unwrap().licenses)
            .collect()
    }

    fn spdx(id: &str) -> License {
        License::Spdx { id: id.into() }
    }

    #[test]
    fn a_compound_nixpkgs_license_lists_every_part() {
        let expected = vec![spdx("Unlicense"), spdx("MIT")];
        assert_eq!(
            licenses_of_flake("compound", "OR [ unlicense mit ]"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn nested_nixpkgs_licenses_are_flattened() {
        let expected = vec![
            spdx("MIT"),
            spdx("Unlicense"),
            License::Name {
                name: "unfree".into(),
            },
        ];
        assert_eq!(
            licenses_of_flake(
                "nested",
                r#"[ (WITH mit { spdxId = "LLVM-exception"; }) (AND [ (OR [ unlicense ]) "unfree" ]) ]"#
            ),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn a_license_that_contains_itself_ends() {
        for licenses in licenses_of_flake("itself", "itself") {
            assert!(licenses.iter().all(|license| *license == spdx("MIT")));
            assert!(!licenses.is_empty());
        }
    }
}
