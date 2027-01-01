/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::convert::Infallible;

use gradient_db::DbContext;
use gradient_entity::StorePathError;
use gradient_types::checked_uploader_stated_store_path_metadata::{
    CheckedUploadedStorePathReferencesDeriverAndContentAddress, UploaderStatedFieldError,
};
use gradient_types::ids::ProjectId;
use gradient_types::{MappingError, StorePathMapper};
use gradient_wire::messages::{BuildFailureKind, ClientMessage, ServerMessage};
use gradient_wire::types::{
    BuildOutput, BuildSpec, CachedPath, EvalShardOutcome, FlakeSource, ImportOutcome, InputOutcome,
    Job, JobUpdateKind, Realisation, StepResult, UploadMetadata, UploadObject,
};
use serde_json::Value;

use super::refusal::refuse;
use super::socket::ProtoWriter;

struct TextMapper<'a, E> {
    mapper: &'a StorePathMapper,
    map: fn(&StorePathMapper, &str) -> Result<String, E>,
}

impl<E> TextMapper<'_, E> {
    fn path(&self, text: &mut String) -> Result<(), E> {
        if !text.is_empty() {
            *text = (self.map)(self.mapper, text)?;
        }
        Ok(())
    }

    fn paths(&self, texts: &mut [String]) -> Result<(), E> {
        texts.iter_mut().try_for_each(|text| self.path(text))
    }

    fn json_store_path(&self, json: &mut String) -> Result<(), E> {
        let Ok(mut value) = serde_json::from_str::<Value>(json) else {
            return Ok(());
        };
        let Some(Value::String(path)) = value.get_mut("storePath") else {
            return Ok(());
        };
        self.path(path)?;
        *json = value.to_string();
        Ok(())
    }
}

fn inbound(mapper: &StorePathMapper) -> TextMapper<'_, StorePathError> {
    TextMapper {
        mapper,
        map: StorePathMapper::inbound_text_if_exact_store_path,
    }
}

fn outbound(mapper: &StorePathMapper) -> TextMapper<'_, Infallible> {
    TextMapper {
        mapper,
        map: |mapper, text| {
            Ok(mapper
                .outbound_text(text)
                .unwrap_or_else(|_| text.to_owned()))
        },
    }
}

pub(super) fn inbound_message(
    mut msg: ClientMessage,
    mapper: &StorePathMapper,
) -> Result<ClientMessage, StorePathError> {
    let paths = inbound(mapper);
    match &mut msg {
        ClientMessage::JobUpdate { update, .. } => inbound_update(update, &paths)?,
        ClientMessage::JobFailed {
            kind: BuildFailureKind::CorruptEvalCache,
            ..
        } => {}
        ClientMessage::JobFailed { missing_paths, .. } => paths.paths(missing_paths)?,
        ClientMessage::CacheQuery {
            paths: queried,
            nar_sizes,
            ..
        } => inbound_queried(queried, nar_sizes, &paths),
        ClientMessage::QueryKnownDerivations { drv_paths, .. }
        | ClientMessage::ImportRequest { drv_paths, .. } => paths.paths(drv_paths)?,
        ClientMessage::NarRequest {
            paths: requested, ..
        }
        | ClientMessage::NarBatchRequest {
            paths: requested, ..
        } => paths.paths(requested)?,
        ClientMessage::NarRequestResume { store_path, .. }
        | ClientMessage::UploadRequest {
            object: UploadObject::Nar { store_path },
            ..
        } => paths.path(store_path)?,
        ClientMessage::EvalSourceReady { store_path, .. } => paths.path(store_path)?,
        ClientMessage::UploadOutputs { nars, .. } => {
            for nar in nars {
                paths.path(&mut nar.store_path)?;
            }
        }
        ClientMessage::InputRequest { request, .. } => paths.json_store_path(request)?,
        ClientMessage::InputFetched {
            outcome: InputOutcome::Fetched { response },
            ..
        } => paths.json_store_path(response)?,
        _ => {}
    }
    Ok(msg)
}

fn inbound_queried(
    queried: &mut Vec<String>,
    nar_sizes: &mut Vec<Option<u64>>,
    paths: &TextMapper<StorePathError>,
) {
    let mapped: Vec<bool> = queried
        .iter_mut()
        .map(|path| paths.path(path).is_ok())
        .collect();
    if nar_sizes.len() == mapped.len() {
        retain_mapped(nar_sizes, &mapped);
    }
    retain_mapped(queried, &mapped);
}

fn retain_mapped<T>(items: &mut Vec<T>, mapped: &[bool]) {
    let mut mapped = mapped.iter();
    items.retain(|_| mapped.next().copied().unwrap_or(false));
}

fn inbound_build_outputs(
    outputs: &mut [BuildOutput],
    paths: &TextMapper<StorePathError>,
) -> Result<(), StorePathError> {
    for output in outputs {
        paths.path(&mut output.store_path)?;
        TextMapper {
            mapper: paths.mapper,
            map: StorePathMapper::stored_hash_text_from_inbound_hash_text,
        }
        .path(&mut output.hash)?;
        output.products.retain_mut(|product| {
            match paths.mapper.inbound_if_store_path(&product.path) {
                Ok(stored) => {
                    product.path = stored;
                    true
                }
                Err(error) => {
                    tracing::warn!(product = %product.path, %error, "Drop build product because the path has a segment that is empty, dot, backslash, or control character");
                    false
                }
            }
        });
    }
    Ok(())
}

fn inbound_update(
    update: &mut JobUpdateKind,
    paths: &TextMapper<StorePathError>,
) -> Result<(), StorePathError> {
    match update {
        JobUpdateKind::EvalResult { derivations, .. } => {
            for derivation in derivations {
                paths.path(&mut derivation.drv_path)?;
                for output in &mut derivation.outputs {
                    paths.path(&mut output.path)?;
                }
                paths.paths(&mut derivation.dependencies)?;
                paths.paths(&mut derivation.input_sources)?;
                if let Some(exec) = &mut derivation.exec {
                    exec.program = paths.mapper.inbound_if_store_path(&exec.program)?;
                    if let Some(image) = &mut exec.image {
                        *image = paths.mapper.inbound_if_store_path(image)?;
                    }
                }
            }
        }
        JobUpdateKind::EvalStats(report) => {
            for node in &mut report.flake_nodes {
                if let Some(drv_path) = &mut node.drv_path {
                    paths.path(drv_path)?;
                }
            }
        }
        JobUpdateKind::FetchResult {
            flake_source: Some(flake_source),
            ..
        } => paths.path(flake_source)?,
        JobUpdateKind::BuildOutput { outputs, .. } => inbound_build_outputs(outputs, paths)?,
        JobUpdateKind::EarlyBuildOutput {
            outputs, inputs, ..
        } => {
            inbound_build_outputs(outputs, paths)?;
            for input in inputs {
                paths.path(&mut input.store_path)?;
            }
        }
        JobUpdateKind::StepResult(result) => {
            for store_path in result.iter_store_paths_mut() {
                paths.path(store_path)?;
            }
            if let StepResult::OutputFiles(reports) = result {
                for report in reports {
                    let mut dropped = 0u32;
                    let mut keep = |path: &mut String| {
                        let is_valid = rewrite_store_path(paths.mapper, path);
                        dropped += u32::from(!is_valid);
                        is_valid
                    };
                    let mut seen = HashSet::new();
                    report
                        .linked_store_paths
                        .retain_mut(|path| keep(path) && seen.insert(path.clone()));
                    for file in &mut report.files {
                        file.interpreter.take_if(|path| !keep(path));
                    }
                    if dropped > 0 {
                        tracing::warn!(store_path = %report.store_path, count = dropped, "Drop reported paths because they do not lie in a valid store path");
                    }
                }
            }
        }
        JobUpdateKind::SbomEvalReport(reports) => {
            for report in reports {
                paths.path(&mut report.drv_path)?;
                for path in [&mut report.src_path, &mut report.nixpkgs_source_store_path] {
                    path.take_if(|path| !rewrite_store_path(paths.mapper, path));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn rewrite_store_path(mapper: &StorePathMapper, path: &mut String) -> bool {
    let store_path_length = path
        .match_indices('/')
        .nth(3)
        .map_or(path.len(), |(index, _)| index);
    match mapper.map_and_validate_build_product_path(&path[..store_path_length]) {
        Ok(stored) => {
            *path = stored;
            true
        }
        Err(error) => {
            tracing::debug!(%path, %error, "invalid path in the report of an output");
            false
        }
    }
}

pub(super) async fn inbound_or_refuse(
    writer: &ProtoWriter,
    mapper: &StorePathMapper,
    msg: ClientMessage,
) -> Option<ClientMessage> {
    match inbound_message(msg.clone(), mapper) {
        Ok(mapped) => Some(mapped),
        Err(e) => {
            refuse(writer, &msg, &e.to_string()).await;
            None
        }
    }
}

pub(super) fn check_nar_upload_metadata(
    metadata: &UploadMetadata,
    mapper: &StorePathMapper,
) -> Result<
    Option<CheckedUploadedStorePathReferencesDeriverAndContentAddress>,
    UploaderStatedFieldError,
> {
    let UploadMetadata::Nar(meta) = metadata else {
        return Ok(None);
    };
    CheckedUploadedStorePathReferencesDeriverAndContentAddress::checked_from_references_deriver_and_content_address(
        meta.references.clone(),
        meta.deriver.clone(),
        meta.ca.clone(),
    )?
    .rewrite_reference_and_deriver_hashes_to_stored_hashes(mapper)
    .map(Some)
}

pub(super) fn outbound_message(mut msg: ServerMessage, mapper: &StorePathMapper) -> ServerMessage {
    let paths = outbound(mapper);
    let Ok(()) = outbound_fields(&mut msg, &paths);
    msg
}

fn outbound_fields(
    msg: &mut ServerMessage,
    paths: &TextMapper<Infallible>,
) -> Result<(), Infallible> {
    match msg {
        ServerMessage::AssignJob {
            job,
            uncommitted_input_paths,
            ..
        } => match job {
            Job::Build(build) => {
                paths.paths(uncommitted_input_paths)?;
                rewrite_build_spec_paths(&mut build.build, paths)?;
            }
            Job::Compute(compute) => {
                paths.paths(uncommitted_input_paths)?;
                rewrite_build_spec_paths(&mut compute.build, paths)?;
            }
            Job::Flake(flake) => {
                if let FlakeSource::Cached { store_path, .. } = &mut flake.source {
                    paths.path(store_path)?;
                }
            }
            Job::Exec(exec) => {
                paths.path(&mut exec.program)?;
                exec.context.repository = paths
                    .mapper
                    .outbound_if_store_path(&exec.context.repository);
                if let Some(image) = &mut exec.image {
                    paths.path(image)?;
                }
            }
        },
        ServerMessage::DownloadPendingInputs {
            build,
            pending_input_paths,
            ..
        } => {
            paths.paths(pending_input_paths)?;
            rewrite_build_spec_paths(build, paths)?;
        }
        ServerMessage::CacheStatus { cached, .. }
        | ServerMessage::InputsCommitted { paths: cached, .. } => {
            for entry in cached {
                to_worker_path(entry, paths)?;
            }
        }
        ServerMessage::KnownDerivations { known, .. } => paths.paths(known)?,
        ServerMessage::ImportResult {
            outcome: ImportOutcome::Failed { drv_path, .. } | ImportOutcome::Unknown { drv_path },
            ..
        } => paths.path(drv_path)?,
        ServerMessage::ImportResult {
            outcome: ImportOutcome::Completed { realisations },
            ..
        } => outbound_realisations(realisations, paths)?,
        ServerMessage::EvalShardReply {
            outcome: EvalShardOutcome::Source { store_path, .. },
            ..
        } => paths.path(store_path)?,
        ServerMessage::EvalShardReply {
            outcome: EvalShardOutcome::Shard(shard),
            ..
        } => paths.paths(&mut shard.drv_paths)?,
        ServerMessage::FetchInput { request, .. } => paths.json_store_path(request)?,
        ServerMessage::UploadPathResults { rejected, .. } => {
            for (store_path, _) in rejected {
                paths.path(store_path)?;
            }
        }
        ServerMessage::InputResult {
            outcome: InputOutcome::Fetched { response },
            ..
        } => paths.json_store_path(response)?,
        _ => {}
    }
    Ok(())
}

fn rewrite_build_spec_paths(
    spec: &mut BuildSpec,
    paths: &TextMapper<Infallible>,
) -> Result<(), Infallible> {
    paths.path(&mut spec.drv_path)?;
    for output in &mut spec.outputs {
        paths.path(&mut output.path)?;
    }
    outbound_realisations(&mut spec.input_realisations, paths)?;
    for entry in &mut spec.missing_input_paths {
        to_worker_path(entry, paths)?;
    }
    for file in &mut spec.missing_drv_files {
        paths.path(&mut file.path)?;
    }
    Ok(())
}

fn outbound_realisations(
    realisations: &mut [Realisation],
    paths: &TextMapper<Infallible>,
) -> Result<(), Infallible> {
    for realisation in realisations {
        paths.path(&mut realisation.drv_path)?;
        paths.path(&mut realisation.path)?;
    }
    Ok(())
}

fn to_worker_path(
    entry: &mut CachedPath,
    paths: &TextMapper<Infallible>,
) -> Result<(), Infallible> {
    paths.path(&mut entry.path)?;
    if let Some(references) = &mut entry.references {
        paths.paths(references)?;
    }
    if let Some(deriver) = &mut entry.deriver {
        paths.path(deriver)?;
    }
    Ok(())
}

pub(super) fn unmapped_project(error: &MappingError) -> String {
    format!("the project's store paths cannot be mapped: {error}")
}

pub(super) async fn project_mapper(db: &DbContext, project: ProjectId) -> Option<StorePathMapper> {
    db.project_mapper(project)
        .await
        .inspect_err(|error| tracing::warn!(%project, "{}", unmapped_project(error)))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
    use gradient_types::StorePathMapper;
    use gradient_types::ids::CacheId;
    use gradient_wire::messages::ServerMessage;
    use gradient_wire::types::{
        BuildJob, BuildOutput, BuildProduct, BuildSpec, DerivationMetaReport, DerivationOutput,
        DiscoveredDerivation, ExecJob, ExecSpec, Job, JobContext, JobUpdateKind, NarUploadMetadata,
        OutputFile, OutputFileReport, StepResult, UploadMetadata,
    };
    use std::sync::Arc;

    const O: &str = EXAMPLE_ORIGINAL_HASH;
    const S: &str = EXAMPLE_STORED_HASH;

    fn mapper() -> StorePathMapper {
        StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil())
    }

    #[test]
    fn every_path_of_an_eval_result_is_mapped_inbound() {
        let derivation = DiscoveredDerivation {
            attr: "a".into(),
            drv_path: format!("/nix/store/{O}-a.drv"),
            outputs: vec![
                DerivationOutput {
                    name: "out".into(),
                    path: format!("/nix/store/{O}-a"),
                },
                DerivationOutput {
                    name: "dev".into(),
                    path: String::new(),
                },
            ],
            dependencies: vec![format!("/nix/store/{O}-b.drv")],
            input_sources: vec![format!("/nix/store/{O}-src")],
            ..Default::default()
        };
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update: JobUpdateKind::EvalResult {
                derivations: vec![derivation],
                warnings: vec![],
                errors: vec![],
            },
            update_number: 0,
        };
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::EvalResult { derivations, .. },
            ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("an EvalResult stays an EvalResult")
        };
        assert_eq!(derivations[0].attr, "a");
        assert_eq!(derivations[0].drv_path, format!("/nix/store/{S}-a.drv"));
        assert_eq!(derivations[0].outputs[0].path, format!("/nix/store/{S}-a"));
        assert_eq!(derivations[0].outputs[1].path, "");
        assert_eq!(
            derivations[0].dependencies,
            vec![format!("/nix/store/{S}-b.drv")]
        );
        assert_eq!(
            derivations[0].input_sources,
            vec![format!("/nix/store/{S}-src")]
        );
    }

    #[test]
    fn eval_result_maps_discovered_derivation_exec_program_and_exec_image_from_inbound_to_stored() {
        let derivation = DiscoveredDerivation {
            attr: "a".into(),
            drv_path: format!("/nix/store/{O}-a.drv"),
            exec: Some(ExecSpec {
                program: format!("/nix/store/{O}-app/bin/app"),
                image: Some(format!("/nix/store/{O}-img")),
                ..Default::default()
            }),
            ..Default::default()
        };
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update: JobUpdateKind::EvalResult {
                derivations: vec![derivation],
                warnings: vec![],
                errors: vec![],
            },
            update_number: 0,
        };
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::EvalResult { derivations, .. },
            ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("an EvalResult stays an EvalResult")
        };
        let exec = derivations[0].exec.as_ref().unwrap();
        assert_eq!(exec.program, format!("/nix/store/{S}-app/bin/app"));
        assert_eq!(exec.image, Some(format!("/nix/store/{S}-img")));
    }

    #[test]
    fn a_build_product_keeps_its_path_inside_the_output() {
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update: JobUpdateKind::BuildOutput {
                build_id: "b1".into(),
                outputs: vec![BuildOutput {
                    name: "out".into(),
                    store_path: format!("/nix/store/{O}-a"),
                    hash: O.into(),
                    nar_size: None,
                    nar_hash: None,
                    products: vec![BuildProduct {
                        file_type: "doc".into(),
                        subtype: "pdf".into(),
                        name: "doc.pdf".into(),
                        path: format!("/nix/store/{O}-a/doc.pdf"),
                        size: None,
                    }],
                }],
                metrics: None,
                substituted: false,
                used_compile_cache: false,
            },
            update_number: 0,
        };
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::BuildOutput { outputs, .. },
            ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("a BuildOutput stays a BuildOutput")
        };
        assert_eq!(outputs[0].store_path, format!("/nix/store/{S}-a"));
        assert_eq!(outputs[0].hash, S);
        assert_eq!(
            outputs[0].products[0].path,
            format!("/nix/store/{S}-a/doc.pdf")
        );
    }

    #[test]
    fn a_build_product_outside_the_store_is_admitted_unchanged() {
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update: JobUpdateKind::BuildOutput {
                build_id: "b1".into(),
                outputs: vec![BuildOutput {
                    name: "out".into(),
                    store_path: format!("/nix/store/{O}-a"),
                    hash: O.into(),
                    nar_size: None,
                    nar_hash: None,
                    products: vec![BuildProduct {
                        file_type: "doc".into(),
                        subtype: "pdf".into(),
                        name: "manual.pdf".into(),
                        path: "share/doc/manual.pdf".into(),
                        size: None,
                    }],
                }],
                metrics: None,
                substituted: false,
                used_compile_cache: false,
            },
            update_number: 0,
        };
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::BuildOutput { outputs, .. },
            ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("a BuildOutput stays a BuildOutput")
        };
        assert_eq!(outputs[0].products[0].path, "share/doc/manual.pdf");
    }

    #[test]
    fn inbound_message_refuses_eval_source_ready_store_path_with_sub_path_or_parent_directory_path()
    {
        for store_path in [
            format!("/nix/store/{O}-source/sub"),
            format!("/nix/store/{O}-source/../x"),
        ] {
            let msg = ClientMessage::EvalSourceReady {
                job_id: "j1".into(),
                store_path: store_path.clone(),
                fingerprint: "f".into(),
            };
            assert!(inbound_message(msg, &mapper()).is_err(), "{store_path}");
        }
    }

    #[test]
    fn build_output_report_drops_product_with_bad_sub_path_segment_and_keeps_valid_product() {
        let product = |path: String| BuildProduct {
            file_type: "doc".into(),
            subtype: "pdf".into(),
            name: "doc.pdf".into(),
            path,
            size: None,
        };
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update: JobUpdateKind::BuildOutput {
                build_id: "b1".into(),
                outputs: vec![BuildOutput {
                    name: "out".into(),
                    store_path: format!("/nix/store/{O}-a"),
                    hash: O.into(),
                    nar_size: None,
                    nar_hash: None,
                    products: vec![
                        product(format!("/nix/store/{O}-a/../doc.pdf")),
                        product(format!("/nix/store/{O}-a/share/doc/a b.pdf")),
                    ],
                }],
                metrics: None,
                substituted: false,
                used_compile_cache: false,
            },
            update_number: 0,
        };
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::BuildOutput { outputs, .. },
            ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("a BuildOutput stays a BuildOutput")
        };
        assert_eq!(
            outputs[0].products,
            vec![product(format!("/nix/store/{S}-a/share/doc/a b.pdf"))]
        );
    }

    fn inbound_job_update(update: JobUpdateKind) -> Result<JobUpdateKind, StorePathError> {
        let msg = ClientMessage::JobUpdate {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            update,
            update_number: 0,
        };
        let ClientMessage::JobUpdate { update, .. } = inbound_message(msg, &mapper())? else {
            panic!("a JobUpdate stays a JobUpdate")
        };
        Ok(update)
    }

    fn output_file_report(
        store_path: String,
        linked_store_paths: Vec<String>,
        interpreters: Vec<Option<String>>,
    ) -> JobUpdateKind {
        JobUpdateKind::StepResult(StepResult::OutputFiles(vec![OutputFileReport {
            store_path,
            linked_store_paths,
            files: interpreters
                .into_iter()
                .map(|interpreter| OutputFile {
                    path: "bin/x".into(),
                    interpreter,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }]))
    }

    #[test]
    fn a_dependency_description_maps_its_derivation_path() {
        let report = |drv_path: String, src_path: Option<String>| {
            JobUpdateKind::SbomEvalReport(vec![DerivationMetaReport {
                drv_path,
                nixpkgs_source_store_path: src_path.clone(),
                src_path,
                homepage: Some(format!("/nix/store/{O}-page")),
                ..Default::default()
            }])
        };

        assert_eq!(
            inbound_job_update(report(
                format!("/nix/store/{O}-a.drv"),
                Some(format!("/nix/store/{O}-source"))
            )),
            Ok(report(
                format!("/nix/store/{S}-a.drv"),
                Some(format!("/nix/store/{S}-source"))
            ))
        );
        assert_eq!(
            inbound_job_update(report(
                format!("/nix/store/{O}-a.drv"),
                Some("/nix/store/abc-source".into())
            )),
            Ok(report(format!("/nix/store/{S}-a.drv"), None))
        );
        assert!(inbound_job_update(report("/nix/store/abc-a.drv".into(), None)).is_err());
    }

    #[test]
    fn an_output_file_report_maps_its_paths_and_cuts_links_and_interpreters_to_the_store_path() {
        let reported = output_file_report(
            format!("/nix/store/{O}-a"),
            vec![
                format!("/nix/store/{O}-lock"),
                format!("/nix/store/{O}-src/Cargo.lock"),
                format!("/nix/store/{O}-src/package.json"),
                format!("/nix/store/{O}-src"),
            ],
            vec![Some(format!("/nix/store/{O}-bash/bin/bash")), None],
        );

        assert_eq!(
            inbound_job_update(reported),
            Ok(output_file_report(
                format!("/nix/store/{S}-a"),
                vec![
                    format!("/nix/store/{S}-lock"),
                    format!("/nix/store/{S}-src")
                ],
                vec![Some(format!("/nix/store/{S}-bash")), None],
            ))
        );
        assert!(
            inbound_job_update(output_file_report(
                "/nix/store/abc-a".into(),
                vec![],
                vec![]
            ))
            .is_err(),
            "an invalid output path refuses the report"
        );
    }

    #[test]
    fn an_invalid_interpreter_or_link_is_dropped_and_the_report_stays() {
        let invalid = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bash/bin/bash";
        let reported = output_file_report(
            format!("/nix/store/{O}-a"),
            vec![
                invalid.into(),
                "/etc/passwd".into(),
                String::new(),
                format!("/nix/store/{O}-lock"),
            ],
            vec![Some(invalid.into()), Some("/bin/sh".into())],
        );

        assert_eq!(
            inbound_job_update(reported),
            Ok(output_file_report(
                format!("/nix/store/{S}-a"),
                vec![format!("/nix/store/{S}-lock")],
                vec![None, None],
            ))
        );
    }

    #[test]
    fn an_input_request_maps_its_store_path_key() {
        let request = |hash: &str| {
            format!(
                r#"{{"builtin":"fetchTree","args":{{"type":"tarball","url":"https://example.com/x.tar.gz"}},"storePath":"/nix/store/{hash}-input"}}"#
            )
        };
        let msg = ClientMessage::InputRequest {
            job_id: "j1".into(),
            request_id: "r1".into(),
            request: request(O),
        };
        let ClientMessage::InputRequest {
            request: mapped, ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("an InputRequest stays an InputRequest")
        };
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(json(&mapped), json(&request(S)));
    }

    #[test]
    fn upload_metadata_maps_its_references_and_deriver() {
        let metadata = UploadMetadata::Nar(Box::new(NarUploadMetadata {
            file_hash: "sha256:f".into(),
            file_size: 1,
            nar_size: 1,
            nar_hash: "sha256:n".into(),
            references: vec![format!("{O}-dep")],
            deriver: Some(format!("{O}-a.drv")),
            ca: Some("fixed:r:sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf".into()),
            multipart: None,
        }));
        let stated = check_nar_upload_metadata(&metadata, &mapper())
            .unwrap()
            .expect("NAR metadata is checked");
        assert_eq!(stated.references(), [format!("{S}-dep")]);
        assert_eq!(stated.deriver(), Some(format!("{S}-a.drv").as_str()));
        assert_eq!(
            stated.checked_content_address_text(),
            Some("fixed:r:sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf")
        );
    }

    #[test]
    fn a_short_hash_is_malformed() {
        let msg = ClientMessage::NarRequest {
            job_id: "j1".into(),
            paths: vec!["/nix/store/abc-a".into()],
        };
        assert!(inbound_message(msg, &mapper()).is_err());
    }

    #[test]
    fn a_cache_query_drops_only_its_malformed_paths() {
        let msg = ClientMessage::CacheQuery {
            job_id: "j1".into(),
            query_id: "q1".into(),
            paths: vec!["/nix/store/abc-a".into(), format!("/nix/store/{O}-b")],
            mode: gradient_wire::types::QueryMode::Push,
            nar_sizes: vec![Some(1), Some(2)],
            external: false,
        };
        let ClientMessage::CacheQuery {
            paths, nar_sizes, ..
        } = inbound_message(msg, &mapper()).unwrap()
        else {
            panic!("a CacheQuery stays a CacheQuery")
        };
        assert_eq!(paths, vec![format!("/nix/store/{S}-b")]);
        assert_eq!(nar_sizes, vec![Some(2)]);
    }

    #[test]
    fn a_corrupt_eval_cache_failure_keeps_its_fingerprint() {
        let fingerprint = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let msg = ClientMessage::JobFailed {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            error: "corrupt".into(),
            kind: BuildFailureKind::CorruptEvalCache,
            missing_paths: vec![fingerprint.into()],
            spans: Vec::new(),
            elapsed_ms: 0,
            metrics: None,
        };
        let ClientMessage::JobFailed { missing_paths, .. } =
            inbound_message(msg, &mapper()).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(missing_paths, vec![fingerprint]);
    }

    #[test]
    fn an_assigned_build_names_original_paths() {
        let msg = ServerMessage::AssignJob {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            job: Job::Build(BuildJob {
                build: BuildSpec {
                    build_id: "b1".into(),
                    drv_path: format!("{S}-a.drv"),
                    kind: Default::default(),
                    is_fixed_output: false,
                    outputs: vec![DerivationOutput {
                        name: "out".into(),
                        path: format!("/nix/store/{S}-a"),
                    }],
                    timeout_secs: None,
                    max_silent_secs: None,
                    build_cores: None,
                    input_realisations: vec![Realisation {
                        drv_path: format!("/nix/store/{S}-dep.drv"),
                        output: "out".into(),
                        path: format!("/nix/store/{S}-dep"),
                    }],
                    ..Default::default()
                },
                requirement: Default::default(),
            }),
            cluster: None,
            ssh_key: None,
            uncommitted_input_paths: Vec::new(),
            ssh_host_keys: Vec::new(),
            https_git_credentials: Vec::new(),
            git_credential_scope: None,
        };
        let ServerMessage::AssignJob {
            job: Job::Build(job),
            ..
        } = outbound_message(msg, &mapper())
        else {
            panic!("an AssignJob stays an AssignJob")
        };
        assert_eq!(job.build.drv_path, format!("{O}-a.drv"));
        assert_eq!(job.build.outputs[0].path, format!("/nix/store/{O}-a"));
        assert_eq!(
            job.build.input_realisations,
            vec![Realisation {
                drv_path: format!("/nix/store/{O}-dep.drv"),
                output: "out".into(),
                path: format!("/nix/store/{O}-dep"),
            }]
        );
    }

    #[test]
    fn an_assigned_build_names_original_uncommitted_input_paths() {
        let msg = ServerMessage::AssignJob {
            job_id: "j1".into(),
            assignment_id: "a1".into(),
            job: Job::Build(BuildJob {
                build: BuildSpec::default(),
                requirement: Default::default(),
            }),
            cluster: None,
            ssh_key: None,
            uncommitted_input_paths: vec![format!("/nix/store/{S}-dep")],
            ssh_host_keys: Vec::new(),
            https_git_credentials: Vec::new(),
            git_credential_scope: None,
        };
        let ServerMessage::AssignJob {
            uncommitted_input_paths,
            ..
        } = outbound_message(msg, &mapper())
        else {
            panic!("an AssignJob stays an AssignJob")
        };
        assert_eq!(uncommitted_input_paths, vec![format!("/nix/store/{O}-dep")]);
    }

    #[test]
    fn committed_inputs_name_original_store_paths() {
        let msg = ServerMessage::InputsCommitted {
            job_id: "j1".into(),
            paths: vec![CachedPath {
                path: format!("/nix/store/{S}-dep"),
                references: Some(vec![format!("/nix/store/{S}-dep")]),
                ..CachedPath::default()
            }],
        };
        let ServerMessage::InputsCommitted { paths, .. } = outbound_message(msg, &mapper()) else {
            panic!("an InputsCommitted stays an InputsCommitted")
        };
        assert_eq!(paths[0].path, format!("/nix/store/{O}-dep"));
        assert_eq!(
            paths[0].references,
            Some(vec![format!("/nix/store/{O}-dep")])
        );
    }

    fn assigned_exec_repository(repository: String) -> String {
        let msg = ServerMessage::AssignJob {
            job_id: "exec:1".into(),
            assignment_id: "a1".into(),
            job: Job::Exec(Box::new(ExecJob {
                program: format!("/nix/store/{S}-app/bin/app"),
                args: vec![],
                env: Default::default(),
                image: None,
                requirement: Default::default(),
                context: JobContext {
                    repository,
                    ..Default::default()
                },
                secrets: vec![],
                keep_running: false,
                timeout_secs: None,
                max_silent_secs: None,
                attempt: 1,
                keep_vm_running: false,
                wait_for_terminal: false,
            })),
            cluster: None,
            ssh_key: None,
            uncommitted_input_paths: Vec::new(),
            ssh_host_keys: Vec::new(),
            https_git_credentials: Vec::new(),
            git_credential_scope: None,
        };
        let ServerMessage::AssignJob {
            job: Job::Exec(job),
            ..
        } = outbound_message(msg, &mapper())
        else {
            panic!("an AssignJob stays an AssignJob")
        };
        job.context.repository
    }

    #[test]
    fn an_exec_job_names_the_original_path_of_an_uploaded_source() {
        assert_eq!(
            assigned_exec_repository(format!("/nix/store/{S}-source")),
            format!("/nix/store/{O}-source")
        );
        let url = "https://gitea.example/c3d2/site.git".to_owned();
        assert_eq!(assigned_exec_repository(url.clone()), url);
    }
}
