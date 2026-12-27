/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Output discovery of a derivation the NSH graph job built, and the failure text of one it
//! could not build.

use anyhow::{Context as _, Result};
use gradient_derivation::parse_drv;
use gradient_util::hydra::parse_hydra_product_line;
use gradient_util::store_path::nix_store_path;
use gradient_wire::messages::{BuildFailureKind, BuildProduct, BuildSpec};
use std::path::Path;
use tracing::warn;

use super::capped_regular_file_below_trusted_root_reader::{
    SizeCappedNoFollowReadError, open_regular_file_below_root_and_read_at_most_max_bytes,
};
pub use super::failure::BuildError;
use super::failure::upload_to_cache_hint;

pub(super) async fn read_drv(drv_path: &str) -> Result<gradient_derivation::Derivation> {
    let bytes = tokio::fs::read(nix_store_path(drv_path))
        .await
        .with_context(|| format!("read {drv_path}"))?;
    parse_drv(&bytes).with_context(|| format!("parse {drv_path}"))
}

/// The outputs the server named, else the ones the derivation file names.
pub(super) fn output_pairs_from_spec_or_drv(
    spec: &BuildSpec,
    drv: &gradient_derivation::Derivation,
) -> Vec<(String, String)> {
    let named: Vec<(String, String)> = spec
        .outputs
        .iter()
        .filter(|o| !o.path.is_empty())
        .map(|o| (o.name.clone(), o.path.clone()))
        .collect();
    if !named.is_empty() {
        return named;
    }
    drv.outputs
        .iter()
        .filter(|o| !o.path.is_empty())
        .map(|o| (o.name.clone(), o.path.clone()))
        .collect()
}

/// The failure of a derivation on the cluster, with the Nix log tail stripped and the hint for a
/// file to add by hand when the derivation is one.
pub(super) async fn graph_failure(
    drv_path: &str,
    kind: BuildFailureKind,
    message: &str,
) -> BuildError {
    warn!(drv = %drv_path, ?kind, error = %message, "build failed on the cluster");
    let mut error = gradient_sources::strip_nix_log_tail(message);
    if let Ok(drv) = read_drv(drv_path).await
        && let Some(file) = drv.manual_file()
    {
        error = format!("{}\n\n{}", error.trim_end(), upload_to_cache_hint(&file));
    }
    BuildError::new(kind, anyhow::anyhow!("{error}"))
}

const MAX_HYDRA_BUILD_PRODUCTS_SIZE_BYTES: u64 = 1024 * 1024;

pub(super) async fn load_products(store_path: &str) -> Vec<BuildProduct> {
    let read = open_regular_file_below_root_and_read_at_most_max_bytes(
        Path::new(store_path),
        Path::new("nix-support/hydra-build-products"),
        MAX_HYDRA_BUILD_PRODUCTS_SIZE_BYTES,
    )
    .await;
    let content = match read {
        Ok(bytes) => String::from_utf8(bytes).map_err(|error| error.to_string()),
        Err(SizeCappedNoFollowReadError::FileOrAncestorDirectoryNotFound { .. }) => {
            return Vec::new();
        }
        Err(error) => Err(error.to_string()),
    };
    let content = match content {
        Ok(content) => content,
        Err(error) => {
            warn!(output = %store_path, %error, "Ignoring the file for the build artifact of the output");
            return Vec::new();
        }
    };
    let mut products = Vec::new();
    for line in content.lines() {
        if let Some((file_type, subtype, path)) = parse_hydra_product_line(line) {
            if !is_build_product_path_inside_build_output_store_path(store_path, &path).await {
                warn!(output = %store_path, product = %path, "Ignore a build artifact outside the output.");
                continue;
            }
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| path.clone());
            let size = tokio::fs::metadata(&path).await.ok().map(|m| m.len());
            products.push(BuildProduct {
                file_type,
                subtype,
                name,
                path,
                size,
            });
        }
    }
    products
}

async fn is_build_product_path_inside_build_output_store_path(output: &str, path: &str) -> bool {
    let product = std::path::Path::new(path);
    let lexically_inside = product.starts_with(output)
        && !product
            .components()
            .any(|c| c == std::path::Component::ParentDir);
    if !lexically_inside {
        return false;
    }
    match (
        tokio::fs::canonicalize(output).await,
        tokio::fs::canonicalize(product).await,
    ) {
        (Ok(output), Ok(product)) => product.starts_with(output),
        (_, Err(e)) => e.kind() == std::io::ErrorKind::NotFound,
        (Err(_), Ok(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drv_with_outputs(outputs: Vec<(&str, &str)>) -> gradient_derivation::Derivation {
        gradient_derivation::Derivation {
            outputs: outputs
                .into_iter()
                .map(|(name, path)| gradient_derivation::DerivationOutput {
                    name: name.to_string(),
                    path: path.to_string(),
                    hash_algo: String::new(),
                    hash: String::new(),
                })
                .collect(),
            input_derivations: vec![],
            input_sources: vec![],
            system: String::new(),
            builder: String::new(),
            args: vec![],
            environment: std::collections::HashMap::new(),
        }
    }

    fn spec_with_outputs(outputs: Vec<(&str, &str)>) -> BuildSpec {
        BuildSpec {
            outputs: outputs
                .into_iter()
                .map(|(name, path)| gradient_wire::messages::DerivationOutput {
                    name: name.to_string(),
                    path: path.to_string(),
                })
                .collect(),
            ..BuildSpec::default()
        }
    }

    #[test]
    fn output_pairs_use_the_outputs_the_server_named() {
        let spec = spec_with_outputs(vec![(
            "out",
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo",
        )]);
        let drv = drv_with_outputs(vec![(
            "out",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo",
        )]);

        let pairs = output_pairs_from_spec_or_drv(&spec, &drv);
        assert_eq!(
            pairs,
            vec![(
                "out".to_string(),
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
            )]
        );
    }

    #[test]
    fn output_pairs_recover_from_drv_when_the_server_named_none() {
        let spec = spec_with_outputs(vec![]);
        let drv = drv_with_outputs(vec![
            ("out", "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"),
            ("dev", "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo-dev"),
        ]);

        let mut pairs = output_pairs_from_spec_or_drv(&spec, &drv);
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (
                    "dev".to_string(),
                    "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo-dev".to_string()
                ),
                (
                    "out".to_string(),
                    "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
                ),
            ]
        );
    }

    #[test]
    fn output_pairs_skip_outputs_with_empty_path() {
        let spec = spec_with_outputs(vec![("ca-out", "")]);
        let drv = drv_with_outputs(vec![
            ("out", "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"),
            ("ca-out", ""),
        ]);

        let pairs = output_pairs_from_spec_or_drv(&spec, &drv);
        assert_eq!(
            pairs,
            vec![(
                "out".to_string(),
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
            )]
        );
    }

    #[test]
    fn output_pairs_returns_empty_for_pure_ca_drv() {
        let spec = spec_with_outputs(vec![]);
        let drv = drv_with_outputs(vec![("out", ""), ("dev", "")]);

        let pairs = output_pairs_from_spec_or_drv(&spec, &drv);
        assert!(pairs.is_empty());
    }

    #[tokio::test]
    async fn load_products_returns_empty_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let products = load_products(dir.path().to_str().unwrap()).await;
        assert!(products.is_empty());
    }

    #[tokio::test]
    async fn load_products_returns_no_products_when_hydra_build_products_is_symlink_to_dev_zero() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        tokio::fs::symlink("/dev/zero", support.join("hydra-build-products"))
            .await
            .unwrap();

        let products = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            load_products(dir.path().to_str().unwrap()),
        )
        .await
        .expect("a device is refused without reading it");

        assert!(products.is_empty(), "{products:?}");
    }

    #[tokio::test]
    async fn load_products_returns_no_products_when_nix_support_symlink_target_directory_has_valid_products_file()
     {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let report_path = dir.path().join("index.html");
        tokio::fs::write(&report_path, b"<html></html>")
            .await
            .unwrap();
        tokio::fs::write(
            elsewhere.path().join("hydra-build-products"),
            format!("file html {}", report_path.display()),
        )
        .await
        .unwrap();
        tokio::fs::symlink(elsewhere.path(), dir.path().join("nix-support"))
            .await
            .unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;

        assert!(products.is_empty(), "{products:?}");
    }

    #[tokio::test]
    async fn load_products_parses_hydra_lines() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let report_path = dir.path().join("index.html");
        tokio::fs::write(&report_path, b"<html></html>")
            .await
            .unwrap();

        let products_file = support.join("hydra-build-products");
        let line = format!("file html {}", report_path.display());
        tokio::fs::write(&products_file, line).await.unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].file_type, "file");
        assert_eq!(products[0].subtype, "html");
        assert_eq!(products[0].name, "index.html");
        assert_eq!(products[0].size, Some(13));
    }

    #[tokio::test]
    async fn load_products_reports_a_missing_artefact_without_size() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let line = format!("file iso {}", dir.path().join("image.iso").display());
        tokio::fs::write(support.join("hydra-build-products"), line)
            .await
            .unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].name, "image.iso");
        assert_eq!(products[0].size, None);
    }

    #[tokio::test]
    async fn load_products_skips_paths_outside_the_output() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        let support = output.join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let secret = root.path().join("secret");
        tokio::fs::write(&secret, b"hidden").await.unwrap();
        tokio::fs::symlink(&secret, output.join("link"))
            .await
            .unwrap();
        let lines = [
            format!("file doc {}", secret.display()),
            format!("file doc {}/../secret", output.display()),
            format!("file doc {}", output.join("link").display()),
        ]
        .join("\n");
        tokio::fs::write(support.join("hydra-build-products"), lines)
            .await
            .unwrap();

        let products = load_products(output.to_str().unwrap()).await;

        assert!(products.is_empty(), "{products:?}");
    }
}
