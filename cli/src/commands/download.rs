/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::attr_spec;
use crate::download_file_path_and_write::{
    DownloadDestination, checked_file_path_in_directory_from_server_file_name,
    create_download_directory_or_verify_existing_directory,
    write_downloaded_byte_chunks_to_destination,
};
use crate::error::{CliError, FileAction};
use crate::input::{
    client_from_config, confirm_change, evaluation_uuid_from_reference, flush_stdout, selected_task,
};
use crate::output::{ExitKind, Output};
use connector::api::{ArtefactTree, ProductArtefact};
use connector::task_evaluation_build_reference_parser::TaskOrEvaluationReference;
use std::io;
use std::path::{Path, PathBuf};

pub async fn handle_download(
    flake_ref: Option<String>,
    evaluation: Option<TaskOrEvaluationReference>,
    products: Option<String>,
    out_dir_arg: Option<PathBuf>,
    replace_existing: bool,
    yes: bool,
    out: Output,
) {
    if out.is_json() && flake_ref.is_none() && products.is_none() {
        out.fail(CliError::MissingArgument("flake ref or --products"));
    }

    let client = client_from_config(out);

    let eval_id = match evaluation {
        Some(reference) => evaluation_uuid_from_reference(&client, &reference, out).await,
        None => pick_latest_evaluation(&client, out).await,
    };

    out.human(format!(
        "Fetching artefact tree for evaluation {}...",
        eval_id
    ));

    let tree = match client.evals().artefacts(&eval_id).await {
        Ok(t) => t,
        Err(e) => out.fail(e),
    };

    let flat = flatten_products(&tree);
    if flat.is_empty() {
        out.ok(&Vec::<String>::new());
        out.human("No artefacts in this evaluation.");
        return;
    }

    let selection = if let Some(spec) = &flake_ref {
        let attrs = attr_spec::parse(spec).unwrap_or_else(|e| out.err(ExitKind::Usage, e));
        let flake_root = std::env::current_dir().ok().map(|cwd| {
            git2::Repository::discover(&cwd)
                .ok()
                .and_then(|repo| repo.workdir().map(Path::to_path_buf))
                .unwrap_or(cwd)
        });
        let attrs = match flake_root {
            Some(dir) if !attr_spec::has_flake_nix(&dir) => {
                let system = attr_spec::default_nix_system();
                let category = attr_spec::flake_output_category(&dir);
                attrs
                    .iter()
                    .map(|attr| attr_spec::qualify_attr(attr, &system, category))
                    .collect()
            }
            _ => attrs,
        };
        select_by_attrs(&flat, &attrs).unwrap_or_else(|e| out.err(ExitKind::Api, e))
    } else if let Some(spec) = &products {
        parse_selection_spec(spec, flat.len()).unwrap_or_else(|e| out.err(ExitKind::Usage, e))
    } else if out.is_json() {
        out.fail(CliError::MissingArgument("flake ref or --products"))
    } else {
        interactive_select(&flat, out)
    };

    if selection.is_empty() {
        out.ok(&Vec::<String>::new());
        out.human("No products selected.");
        return;
    }

    let selected_without_seeing_names = flake_ref.is_some() || products.is_some();
    let ask_first = selected_without_seeing_names && out_dir_arg.is_none();
    let out_dir =
        out_dir_arg.unwrap_or_else(|| std::env::current_dir().expect("read current directory"));

    if !out_dir.exists() {
        std::fs::create_dir_all(&out_dir)
            .unwrap_or_else(|e| out.fail(CliError::file(FileAction::Create, &out_dir, e)));
    }

    let destinations = build_product_download_destination_path_with_collision_subdirectory(
        &flat, &selection, &out_dir,
    )
    .unwrap_or_else(|e| out.fail(e));
    if ask_first {
        for (&idx, destination) in selection.iter().zip(&destinations) {
            let name = destination.strip_prefix(&out_dir).unwrap_or(destination);
            let size = flat[idx]
                .product
                .size
                .map(|size| format!(" ({})", human_size(size)))
                .unwrap_or_default();
            out.progress(format!("  {}{size}", name.display()));
        }
        let count = destinations.len();
        let directory = out_dir.display();
        if !confirm_change(&format!("Download {count} files to {directory}?"), yes, out) {
            return;
        }
    }
    let mut downloaded: Vec<String> = Vec::new();

    for (idx, dest) in selection.into_iter().zip(destinations) {
        let p = &flat[idx];
        let display_name = product_filename(p.product);
        out.human(format!("Downloading {}...", display_name));
        let chunks = match client
            .builds()
            .download_file(&p.build_id, &display_name)
            .await
        {
            Ok(chunks) => chunks,
            Err(e) => out.err(
                ExitKind::from(&e),
                format!("Failed to download {}: {}", display_name, e),
            ),
        };
        if let Some(parent) = dest.parent()
            && parent != out_dir
        {
            create_download_directory_or_verify_existing_directory(parent)
                .unwrap_or_else(|e| out.fail(e));
        }
        let destination = DownloadDestination::FileInServerNamedDirectory {
            path: dest,
            replace_existing,
        };
        write_downloaded_byte_chunks_to_destination(chunks, &destination)
            .await
            .unwrap_or_else(|e| out.fail(e));
        out.human(format!("  wrote {}", destination.path().display()));
        downloaded.push(destination.path().display().to_string());
    }

    out.ok(&downloaded);
}

struct FlatProduct<'a> {
    attr: &'a str,
    output_name: &'a str,
    build_id: String,
    product: &'a ProductArtefact,
}

fn flatten_products(tree: &ArtefactTree) -> Vec<FlatProduct<'_>> {
    let mut out = Vec::new();
    for ep in &tree.entry_points {
        for o in &ep.outputs {
            for p in &o.products {
                out.push(FlatProduct {
                    attr: &ep.attr,
                    output_name: &o.name,
                    build_id: ep.build_id.to_string(),
                    product: p,
                });
            }
        }
    }
    out
}

pub(crate) fn product_filename(p: &ProductArtefact) -> String {
    Path::new(&p.path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| p.name.clone())
}

fn build_product_download_destination_path_with_collision_subdirectory(
    flat: &[FlatProduct<'_>],
    selection: &[usize],
    out_dir: &Path,
) -> Result<Vec<PathBuf>, CliError> {
    let names: Vec<String> = selection
        .iter()
        .map(|&idx| product_filename(flat[idx].product))
        .collect();
    names
        .iter()
        .zip(selection)
        .map(|(name, &idx)| {
            let directory = if names.iter().filter(|other| *other == name).count() > 1 {
                checked_file_path_in_directory_from_server_file_name(out_dir, flat[idx].attr)?
            } else {
                out_dir.to_path_buf()
            };
            checked_file_path_in_directory_from_server_file_name(&directory, name)
        })
        .collect()
}

#[expect(
    clippy::disallowed_macros,
    reason = "selection prompt has no server data"
)]
fn interactive_select(flat: &[FlatProduct<'_>], out: Output) -> Vec<usize> {
    out.human("\nAvailable artefacts:");
    for (i, p) in flat.iter().enumerate() {
        out.human(format!(
            "  {:>3}. {} / {} / {}{}",
            i + 1,
            p.attr,
            p.output_name,
            p.product.path,
            p.product
                .size
                .map(|s| format!(" ({})", human_size(s)))
                .unwrap_or_default(),
        ));
    }
    print!(
        "\nSelect products (comma-separated 1-{}, ranges like 1-3, or 'all'): ",
        flat.len()
    );
    flush_stdout(out);

    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .unwrap_or_else(|e| out.fail(CliError::ReadInput("selection".into(), e)));

    parse_selection_spec(input.trim(), flat.len()).unwrap_or_else(|e| out.err(ExitKind::Usage, e))
}

fn parse_selection_spec(spec: &str, total: usize) -> Result<Vec<usize>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    if spec.eq_ignore_ascii_case("all") {
        return Ok((0..total).collect());
    }
    let mut out = std::collections::BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((lo, hi)) = part.split_once('-') {
            let lo: usize = lo
                .trim()
                .parse()
                .map_err(|_| format!("invalid index '{}'", lo))?;
            let hi: usize = hi
                .trim()
                .parse()
                .map_err(|_| format!("invalid index '{}'", hi))?;
            if lo == 0 || hi == 0 || lo > total || hi > total || lo > hi {
                return Err(format!("range '{}' out of bounds 1..={}", part, total));
            }
            for i in lo..=hi {
                out.insert(i - 1);
            }
        } else {
            let n: usize = part
                .parse()
                .map_err(|_| format!("invalid index '{}'", part))?;
            if n == 0 || n > total {
                return Err(format!("index '{}' out of bounds 1..={}", n, total));
            }
            out.insert(n - 1);
        }
    }
    Ok(out.into_iter().collect())
}

fn select_by_attrs(flat: &[FlatProduct<'_>], attrs: &[String]) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    let mut unmatched = Vec::new();
    for want in attrs {
        let mut found = false;
        for (i, p) in flat.iter().enumerate() {
            if p.attr == want {
                if !out.contains(&i) {
                    out.push(i);
                }
                found = true;
            }
        }
        if !found {
            unmatched.push(want.clone());
        }
    }
    if !unmatched.is_empty() {
        let mut available: Vec<&str> = flat.iter().map(|p| p.attr).collect();
        available.sort();
        available.dedup();
        return Err(format!(
            "attr not found in evaluation: {}; available: {}",
            unmatched.join(", "),
            available.join(", "),
        ));
    }
    Ok(out)
}

pub(crate) fn human_size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut i = 0;
    while value >= 1024.0 && i < UNITS.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", value, UNITS[i])
    }
}

async fn pick_latest_evaluation(client: &connector::Client, out: Output) -> String {
    let (project, task) = selected_task(out);
    let evaluations = match client.tasks().evaluations(&project, &task).await {
        Ok(evals) => evals,
        Err(e) => out.fail(e),
    };
    let latest = evaluations.into_iter().next().unwrap_or_else(|| {
        out.err(
            ExitKind::Api,
            format!("No evaluations found for {}/{}.", project, task),
        );
    });
    out.human(format!(
        "Using latest evaluation {} for task {}/{}.",
        latest.id, project, task
    ));
    latest.id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use connector::api::{ArtefactTree, EntryPointArtefacts, OutputArtefacts, ProductArtefact};

    const EVALUATION: &str = "00000000-0000-0000-0000-0000000000e1";
    const BUILD_A: &str = "00000000-0000-0000-0000-0000000000b1";
    const BUILD_B: &str = "00000000-0000-0000-0000-0000000000b2";
    const PRODUCT_A: &str = "00000000-0000-0000-0000-0000000000a1";
    const PRODUCT_B: &str = "00000000-0000-0000-0000-0000000000a2";

    fn make_tree() -> ArtefactTree {
        ArtefactTree {
            evaluation: EVALUATION.parse().unwrap(),
            created_at: "2026-01-01T00:00:00".parse().unwrap(),
            entry_points: vec![
                EntryPointArtefacts {
                    attr: "packages.x86_64-linux.my-app".into(),
                    derivation: "/nix/store/a.drv".into(),
                    build_id: BUILD_A.parse().unwrap(),
                    outputs: vec![OutputArtefacts {
                        name: "out".into(),
                        store_path: "/nix/store/a".into(),
                        products: vec![ProductArtefact {
                            id: PRODUCT_A.parse().unwrap(),
                            file_type: "file".into(),
                            subtype: "".into(),
                            name: "default".into(),
                            path: "/p/my-app-1.0.tar.gz".into(),
                            size: Some(1024),
                        }],
                    }],
                },
                EntryPointArtefacts {
                    attr: "packages.x86_64-linux.cli".into(),
                    derivation: "/nix/store/b.drv".into(),
                    build_id: BUILD_B.parse().unwrap(),
                    outputs: vec![OutputArtefacts {
                        name: "out".into(),
                        store_path: "/nix/store/b".into(),
                        products: vec![ProductArtefact {
                            id: PRODUCT_B.parse().unwrap(),
                            file_type: "file".into(),
                            subtype: "".into(),
                            name: "default".into(),
                            path: "/p/cli-2.tgz".into(),
                            size: None,
                        }],
                    }],
                },
            ],
        }
    }

    #[test]
    fn select_single_attr() {
        let tree = make_tree();
        let flat = flatten_products(&tree);
        let sel = select_by_attrs(&flat, &["packages.x86_64-linux.my-app".to_string()]).unwrap();
        assert_eq!(sel, vec![0]);
    }

    #[test]
    fn select_multiple_attrs() {
        let tree = make_tree();
        let flat = flatten_products(&tree);
        let sel = select_by_attrs(
            &flat,
            &[
                "packages.x86_64-linux.my-app".to_string(),
                "packages.x86_64-linux.cli".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(sel, vec![0, 1]);
    }

    #[test]
    fn select_no_match_lists_available() {
        let tree = make_tree();
        let flat = flatten_products(&tree);
        let err = select_by_attrs(&flat, &["nope".to_string()]).unwrap_err();
        assert!(err.contains("packages.x86_64-linux.my-app"));
        assert!(err.contains("packages.x86_64-linux.cli"));
    }

    #[test]
    fn products_with_the_same_file_name_go_to_their_entry_point_directory() {
        let mut tree = make_tree();
        tree.entry_points[1].outputs[0].products[0].path = "/p/my-app-1.0.tar.gz".into();
        let flat = flatten_products(&tree);

        let out_dir = Path::new("out");
        assert_eq!(
            build_product_download_destination_path_with_collision_subdirectory(
                &flat,
                &[0, 1],
                out_dir
            )
            .unwrap(),
            vec![
                PathBuf::from("out/packages.x86_64-linux.my-app/my-app-1.0.tar.gz"),
                PathBuf::from("out/packages.x86_64-linux.cli/my-app-1.0.tar.gz"),
            ]
        );
        assert_eq!(
            build_product_download_destination_path_with_collision_subdirectory(
                &flat,
                &[1],
                out_dir
            )
            .unwrap(),
            vec![PathBuf::from("out/my-app-1.0.tar.gz")]
        );
    }
}
