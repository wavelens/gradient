/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod answer_expiry;
mod content_answer_suggestions;
mod contents;
mod graph;
mod license_files;
mod limits;
mod lock_file_states;
mod missing_packages;
mod product;
mod same_source_values;
mod subfolder_files;
mod unread_or_unknown;
mod values;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::*;

#[derive(Debug, Clone)]
pub(crate) struct FactsBuilder {
    derivation: DerivationFacts,
    lock_packages: Vec<(
        LockFileAndProgram,
        Result<LockFileReadResult, UnreadLockFileReason>,
    )>,
}

pub(crate) fn store_path(name: &str) -> String {
    let checksum = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |sum, byte| {
        (sum ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    format!("/nix/store/{checksum:016x}0123456789abcdef-{name}")
}

fn same_ecosystems_for_source(names: &[&str]) -> Option<BTreeMap<String, SourceEcosystemSets>> {
    let names: BTreeSet<String> = names.iter().map(|name| (*name).to_owned()).collect();
    let sets = SourceEcosystemSets {
        main_source_ecosystems: names.clone(),
        other_source_ecosystems: names,
    };
    Some([("src".to_owned(), sets)].into())
}

fn first_stored() -> DateTime<Utc> {
    "2026-12-01T09:30:00Z".parse().expect("date is valid")
}

pub(crate) fn license(text: &str) -> LicenseExpression {
    text.parse().expect("license is valid")
}

fn facts(pname: &str, version: &str) -> FactsBuilder {
    let name = if version.is_empty() {
        pname.to_owned()
    } else {
        format!("{pname}-{version}")
    };
    FactsBuilder {
        derivation: DerivationFacts {
            drv_path: Some(format!("{}.drv", store_path(&name))),
            store_path: store_path(&name),
            pname: pname.into(),
            has_own_pname: true,
            version: (!version.is_empty()).then(|| version.into()),
            shipped: true,
            has_source: true,
            source_in_repository: false,
            has_links_to_other_packages: false,
            only_linked_package: None,
            build_folders: Some(String::new()),
            build_command_hash: None,
            source_attributes: [("src".into(), store_path(&format!("{name}-source")))].into(),
            first_stored: first_stored(),
            linked_libraries: vec![],
            unread_static_library_paths: vec![],
            server_reads_static_libs: false,
            nix_license: NixMetaLicense::Missing,
            homepage: None,
            copied_from_pname: None,
            source_urls: vec![],
            derivation_source_urls: vec![],
            cpe: None,
            purls: vec![],
            files: vec![],
            static_packages: vec![],
            license_files: vec![],
            source_tree_license_files: None,
            source_root_manifests: vec![],
            skipped_files: vec![],
            read_stopped_at_size_limit: false,
            unreadable: false,
            source_executables: [].into(),
            windows_program_paths: [].into(),
            main_and_additional_ecosystems_by_source: None,
            output_ecosystems: None,
            may_contain_windows_program: false,
            is_fixed_output: false,
            build_input_names: Some([].into()),
            second_level_build_input_names: [].into(),
            recipe_folder_entry_names: Some([].into()),
            download_and_result_names: Some([].into()),
            references: vec![],
            build_inputs: vec![],
        },
        lock_packages: vec![],
    }
}

pub(crate) fn complete(pname: &str, version: &str) -> FactsBuilder {
    facts(pname, version)
        .nixpkgs_license("MIT")
        .homepage("https://acme.example/gateway")
}

pub(crate) fn config_output(name: &str) -> FactsBuilder {
    facts(name, "").change(|output| {
        output.has_own_pname = false;
        output.has_source = false;
        output.source_attributes.clear();
    })
}

pub(crate) fn program(path: &str) -> PackageFile {
    PackageFile {
        path: path.into(),
        size: 1000,
        executable: true,
        sha512: Some("ab".repeat(64)),
        ..Default::default()
    }
}

pub(crate) fn compiled(path: &str, compiler: &str) -> PackageFile {
    PackageFile {
        compiler: Some(compiler.into()),
        ..program(path)
    }
}

fn shell_script(path: &str) -> PackageFile {
    PackageFile {
        interpreter: Some("/bin/sh".into()),
        ..program(path)
    }
}

fn plain_file(path: &str) -> PackageFile {
    PackageFile {
        executable: false,
        ..program(path)
    }
}

pub(crate) fn archive(path: &str) -> PackageFile {
    PackageFile {
        archive: true,
        ..plain_file(path)
    }
}

pub(crate) fn entry(name: &str, version: &str) -> LockFilePackage {
    LockFilePackage {
        ecosystem: Some("cargo".into()),
        name: name.into(),
        version: version.into(),
        license: Some("ISC".into()),
        author: Some("Ann Author <ann@authors.example>".into()),
        ..Default::default()
    }
}

fn entry_with_dependencies(name: &str, dependencies: &[&str]) -> LockFilePackage {
    LockFilePackage {
        dependencies: dependencies.iter().map(|name| (*name).into()).collect(),
        ..entry(name, "1.0.0")
    }
}

pub(crate) fn listed(packages: impl IntoIterator<Item = LockFilePackage>) -> LockFileReadResult {
    LockFileReadResult {
        packages: packages.into_iter().collect(),
        ..Default::default()
    }
}

impl FactsBuilder {
    pub(crate) fn change(mut self, change: impl FnOnce(&mut DerivationFacts)) -> Self {
        change(&mut self.derivation);
        self
    }

    pub(crate) fn nixpkgs_license(self, text: &str) -> Self {
        self.change(|facts| facts.nix_license = NixMetaLicense::Expression(license(text)))
    }

    fn homepage(self, address: &str) -> Self {
        self.change(|facts| facts.homepage = Some(address.into()))
    }

    pub(crate) fn source_url(self, address: &str) -> Self {
        self.change(|facts| facts.source_urls.push(address.into()))
    }

    fn license_file(self, path: &str, detected: &str, confidence: f32) -> Self {
        self.change(|facts| {
            let file = LicenseFile {
                path: path.into(),
                sha256: format!("sha of {detected}"),
                detected: Some((license(detected), confidence)),
            };
            let in_source = facts.source_tree_license_files.get_or_insert_default();
            in_source.push(file.clone());
            facts.license_files.push(file);
        })
    }

    pub(crate) fn files(self, files: impl IntoIterator<Item = PackageFile>) -> Self {
        self.change(|facts| facts.files.extend(files))
    }

    fn output(self, output: &str) -> Self {
        self.change(|facts| {
            let name = facts.store_path[44..].to_owned();
            facts.store_path = store_path(&format!("{name}-{output}"));
        })
    }

    pub(crate) fn uses(self, others: &[&Self]) -> Self {
        let paths = others.iter().map(|other| other.path());
        self.change(|facts| facts.references.extend(paths))
    }

    pub(crate) fn add_build_inputs(self, others: &[&Self]) -> Self {
        let paths = others.iter().map(|other| other.path());
        self.change(|facts| facts.build_inputs.extend(paths))
    }

    pub(crate) fn lock(
        mut self,
        path: &str,
        sha256: &str,
        read: Result<LockFileReadResult, UnreadLockFileReason>,
    ) -> Self {
        let place = LockFileAndProgram {
            path: path.into(),
            sha256: sha256.into(),
            program_drv_path: self.derivation.drv_path.clone(),
            ..Default::default()
        };
        self.lock_packages.push((place, read));
        self
    }

    fn in_subfolder(mut self) -> Self {
        if let Some((place, _)) = self.lock_packages.last_mut() {
            place.in_subfolder = true;
        }
        self
    }

    fn unread_text(mut self, text: &str) -> Self {
        if let Some((place, _)) = self.lock_packages.last_mut() {
            place.unread_lines_text = text.into();
        }
        self
    }

    fn path(&self) -> String {
        self.derivation.store_path.clone()
    }
}

pub(crate) fn input_with(package: FactsBuilder) -> MergeSbomInput {
    input_of([package])
}

fn input_of(packages: impl IntoIterator<Item = FactsBuilder>) -> MergeSbomInput {
    let mut input = MergeSbomInput::default();
    for package in packages {
        if input.root_paths.is_empty() {
            input.root_paths.push(package.path());
        }
        input.derivations.push(package.derivation);
        input.lock_packages.extend(package.lock_packages);
    }
    input
}

pub(crate) fn release_input(packages: impl IntoIterator<Item = FactsBuilder>) -> MergeSbomInput {
    MergeSbomInput {
        product: Some(CompanyProduct {
            name: "Gateway".into(),
            license: Some(license("LicenseRef-acme-eula")),
        }),
        release: Some(ProductRelease {
            version: Some("2.4.0".into()),
            commit: Some("3f9c1aa".into()),
            repository: Some("https://github.com/acme/gateway".into()),
        }),
        manufacturer: Some(Manufacturer {
            name: "Acme GmbH".into(),
            contact: "info@acme.example".into(),
            security_contact: None,
        }),
        overrides: vec![no_software_needed()],
        ..input_of(packages)
    }
}

fn no_software_needed() -> PackageFieldOverride {
    answer(
        "product",
        AnswerField::AddedPackages,
        Some("not-delivered"),
        None,
        json!([]),
    )
}

pub(crate) fn answer(
    answer_key: &str,
    field: AnswerField,
    question: Option<&str>,
    expected_text: Option<&str>,
    value: Value,
) -> PackageFieldOverride {
    PackageFieldOverride {
        answer_id: Uuid::nil(),
        answer_key: answer_key.into(),
        field,
        question: question.map(Into::into),
        expected_text: expected_text.map(Into::into),
        value,
        reason: Some("checked".into()),
        user: Some("anna".into()),
        other_package_questions: Vec::new(),
    }
}

fn value_answer(answer_key: &str, field: AnswerField, value: Value) -> PackageFieldOverride {
    answer(answer_key, field, None, None, value)
}

fn contents_answer(
    question: &str,
    expected_text: Option<&str>,
    value: Value,
) -> PackageFieldOverride {
    answer(
        "nix:gateway",
        AnswerField::Contents,
        Some(question),
        expected_text,
        value,
    )
}

fn merge(input: &MergeSbomInput) -> BillOfMaterials {
    merge_sbom_inputs(input)
}

pub(crate) fn merge_with(
    input: &MergeSbomInput,
    answers: &[PackageFieldOverride],
) -> BillOfMaterials {
    let mut input = input.clone();
    input.overrides.extend_from_slice(answers);
    merge(&input)
}

fn anna() -> ValueSource {
    ValueSource::Answer {
        user: Some("anna".into()),
        reason: Some("checked".into()),
    }
}

impl BillOfMaterials {
    fn package(&self, id: &str) -> &PackageOrFile {
        self.packages
            .iter()
            .find(|package| package.id == id)
            .unwrap_or_else(|| panic!("no package {id} in {:?}", self.ids()))
    }

    fn ids(&self) -> Vec<&str> {
        self.packages
            .iter()
            .map(|package| package.id.as_str())
            .collect()
    }

    fn asked(&self) -> Vec<(&str, &OpenQuestionKind, Option<&str>)> {
        self.questions
            .iter()
            .map(|open| (open.package.as_str(), &open.kind, open.question.as_deref()))
            .collect()
    }

    fn license_text(&self, id: &str) -> Option<String> {
        self.package(id)
            .license
            .as_ref()
            .map(|license| license.value.to_string())
    }

    fn creator_contact(&self, id: &str) -> Option<&str> {
        self.package(id)
            .creator
            .as_ref()
            .map(|creator| creator.value.email_or_url.as_str())
    }

    fn version_text(&self, id: &str) -> Option<&str> {
        self.package(id)
            .version
            .as_ref()
            .map(|version| version.value.as_str())
    }
}
