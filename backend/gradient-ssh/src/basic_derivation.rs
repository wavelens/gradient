/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::session::Session;
use crate::store_paths::StoredPathInfo;
use gradient_graph::BuildRequestRefusedError;
use gradient_graph::derivation_closure_input_addressed_output_verification::check_input_addressed_output_paths;
use gradient_types::StorePathMapper;
use gradient_util::nar::single_file_nar;
use harmonia_protocol::valid_path_info::{UnkeyedValidPathInfo, ValidPathInfo};
use harmonia_store_aterm::print_derivation_aterm;
use harmonia_store_content_address::ContentAddress;
use harmonia_store_derivation::derivation::{BasicDerivation, DerivationInputs, DerivationT};
use harmonia_store_derivation::derived_path::SingleDerivedPath;
use harmonia_store_path::{StoreDir, StorePath};
use harmonia_store_path_info::NarHash;
use harmonia_utils_hash::Sha256;
use std::collections::{BTreeMap, HashMap};

struct DrvFile {
    path: StorePath,
    aterm: Vec<u8>,
    digest: Sha256,
}

fn drv_file(drv: &BasicDerivation) -> anyhow::Result<DrvFile> {
    let with_inputs = DerivationT {
        name: drv.name.clone(),
        outputs: drv.outputs.clone(),
        inputs: DerivationInputs::<StorePath> {
            srcs: drv.inputs.clone(),
            drvs: BTreeMap::new(),
        },
        platform: drv.platform.clone(),
        builder: drv.builder.clone(),
        args: drv.args.clone(),
        env: drv.env.clone(),
        structured_attrs: drv.structured_attrs.clone(),
    };
    let aterm = print_derivation_aterm(&StoreDir::default(), &with_inputs);
    let digest = Sha256::digest(&aterm);
    let path = gradient_wire::content_addressed_store_path_from_name_address_references::path_for(
        &format!("{}.drv", drv.name),
        &ContentAddress::Text(digest),
        &drv.inputs,
    )?;

    Ok(DrvFile {
        path,
        aterm,
        digest,
    })
}

fn check_recomputable_output_paths(drv: &BasicDerivation) -> anyhow::Result<()> {
    let path = drv_file(drv)?.path;
    let without_input_derivations = DerivationT {
        name: drv.name.clone(),
        outputs: drv.outputs.clone(),
        inputs: drv
            .inputs
            .iter()
            .cloned()
            .map(SingleDerivedPath::Opaque)
            .collect(),
        platform: drv.platform.clone(),
        builder: drv.builder.clone(),
        args: drv.args.clone(),
        env: drv.env.clone(),
        structured_attrs: drv.structured_attrs.clone(),
    };
    check_input_addressed_output_paths(
        &HashMap::from([(path, without_input_derivations)]),
        &HashMap::new(),
    )
    .map(|_| ())
    .map_err(|_| {
        BuildRequestRefusedError(format!(
            "Gradient can't verify the output path of {} without its input derivations. Copy the .drv file to Gradient with its inputs and build the .drv path.",
            drv.name
        ))
        .into()
    })
}

pub async fn import(session: &Session, drv: &BasicDerivation) -> anyhow::Result<String> {
    check_recomputable_output_paths(drv)?;
    let (info, nar) = stored_drv(drv, &session.mapper)?;
    crate::ingest::import(session, &info, nar.as_slice()).await?;
    Ok(info.path.full())
}

fn stored_drv(
    drv: &BasicDerivation,
    mapper: &StorePathMapper,
) -> anyhow::Result<(StoredPathInfo, Vec<u8>)> {
    let file = drv_file(drv)?;
    let nar = single_file_nar(&file.aterm, false);
    let info = ValidPathInfo {
        path: file.path.clone(),
        info: UnkeyedValidPathInfo {
            deriver: None,
            nar_hash: NarHash::digest(&nar),
            references: drv.inputs.clone(),
            registration_time: None,
            nar_size: nar.len() as u64,
            ultimate: false,
            signatures: Default::default(),
            ca: Some(ContentAddress::Text(file.digest)),
            store_dir: StoreDir::default(),
        },
    };

    Ok((StoredPathInfo::inbound(mapper, &info)?, nar))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harmonia_store_aterm::parse_derivation_aterm;

    const ATERM: &[u8] = include_bytes!("../testdata/go-modules.drv");
    const PATH: &str = include_str!("../testdata/go-modules.drv.path");

    #[test]
    fn a_derivation_without_its_input_derivations_is_refused_with_the_way_to_build_it() {
        let named = |aterm: &[u8], name: &str| BasicDerivation {
            name: name.parse().expect("name"),
            ..basic(aterm)
        };
        let dep = named(
            include_bytes!("../testdata/input-addressed-dep.drv"),
            drv_name(include_str!("../testdata/input-addressed-dep.drv.path")),
        );
        let top = named(
            include_bytes!("../testdata/input-addressed-top.drv"),
            drv_name(include_str!("../testdata/input-addressed-top.drv.path")),
        );

        check_recomputable_output_paths(&basic(ATERM)).expect("fixed output");
        check_recomputable_output_paths(&dep).expect("no input derivations");
        let refused = check_recomputable_output_paths(&top)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("build the .drv path"), "{refused}");
    }

    fn drv_name(path: &str) -> &str {
        let (_, name) = path.trim().split_once('-').expect("name");
        name.trim_end_matches(".drv")
    }

    fn basic(aterm: &[u8]) -> BasicDerivation {
        let drv = parse_derivation_aterm(
            &StoreDir::default(),
            aterm,
            "go-modules".parse().expect("name"),
        )
        .expect("aterm");

        DerivationT {
            name: drv.name,
            outputs: drv.outputs,
            inputs: drv
                .inputs
                .into_iter()
                .filter_map(|input| match input {
                    SingleDerivedPath::Opaque(path) => Some(path),
                    SingleDerivedPath::Built { .. } => None,
                })
                .collect(),
            platform: drv.platform,
            builder: drv.builder,
            args: drv.args,
            env: drv.env,
            structured_attrs: drv.structured_attrs,
        }
    }

    #[test]
    fn a_derivation_path_is_computed_over_original_inputs() {
        let mapper = gradient_types::StorePathMapper::for_cache(
            std::sync::Arc::new(gradient_entity::RotatedHashMapping),
            gradient_types::ids::CacheId::nil(),
        );
        let drv = basic(ATERM);

        let (info, nar) = stored_drv(&drv, &mapper).expect("drv");

        let original = gradient_types::OriginalStorePath::parse(PATH.trim()).expect("path");
        assert_eq!(info.path, mapper.inbound(&original));
        assert_eq!(info.original.to_string(), original.base());
        assert_eq!(info.nar_size, nar.len() as u64);
        for input in &drv.inputs {
            let input =
                gradient_types::OriginalStorePath::parse(&input.to_string()).expect("input");
            assert!(
                info.stated
                    .references()
                    .contains(&mapper.inbound(&input).base())
            );
        }
    }

    #[test]
    fn a_fixed_output_derivation_lands_at_the_path_nix_gave_it() {
        let file = drv_file(&basic(ATERM)).expect("drv");

        assert_eq!(file.aterm, ATERM);
        assert_eq!(StoreDir::default().display(&file.path).to_string(), PATH);
    }
}
