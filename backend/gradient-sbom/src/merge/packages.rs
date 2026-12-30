/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};

use super::creator::{
    creator_from_homepage, github_owner_and_repo, is_go_module_host, is_package_registry_host,
    module_parent_path, parse_creator_contact, repository_address_of_go_module,
    repository_owner_address, split_creator_contacts, suggest_creator,
};
use super::files::{
    ExecutableArchivePatterns, has_vm_compiled_extension, is_binary, keep_executables_and_archives,
    output_name, split_store_path,
};
use super::license::{
    PackageLicense, nixpkgs_package_label, parse_license_expression_from_source,
    suggestion_from_text_and_source, suggestion_with_spdx_id,
};
use super::nixos_file_suggestions::{PackageLicenseAndCreatorSource, lookup_package};
use super::same_source_values::SourceValueLookup;
use crate::address::{
    clean_public_address, download_address_without_secrets, is_plain_text, strip_login_from_path,
    strip_qualifier_url_user, strip_secrets_from_address, strip_url_secrets,
};
use crate::answers::{PackageCurrentTexts, PackageFieldOverride};
use crate::input::{DerivationFacts, LockFilePackage, ManifestFile, MergeSbomInput};
use crate::matchable_package_identifiers::escape_cpe_punctuation;
use crate::model::{CreatorContact, CustomLicense, PackageFile, ValueSource, ValueWithSource};
use crate::{LicenseExpression, LicenseOrCreatorSuggestion, NixMetaLicense, source_address};

pub(super) struct PackageDraft<'a> {
    pub(super) facts: PackageFacts,
    pub(super) derivation: Option<DerivationOutputs<'a>>,
    pub(super) depends_on: BTreeSet<usize>,
    pub(super) build_depends_on: BTreeSet<usize>,
    pub(super) dependencies_known: bool,
    pub(super) uploaded_as_answer: bool,
    pub(super) uploaded_dependencies_incomplete: bool,
    pub(super) contents_question_unanswered: bool,
    pub(super) delivered: bool,
    pub(super) raises_questions: bool,
    pub(super) has_contents: bool,
    pub(super) removed: bool,
}

pub(super) struct PackageFacts {
    pub(super) answer_key: String,
    pub(super) ecosystem: Option<String>,
    pub(super) name: ValueWithSource<String>,
    pub(super) version: Option<ValueWithSource<String>>,
    pub(super) needs_version: bool,
    pub(super) current_texts: PackageCurrentTexts,
    pub(super) first_stored: DateTime<Utc>,
    pub(super) store_hash: String,
    pub(super) source_key: Option<String>,
    pub(super) license: PackageLicense,
    pub(super) declared_license: Option<LicenseExpression>,
    pub(super) declared_license_suggestion: Option<LicenseOrCreatorSuggestion>,
    pub(super) creator: Option<ValueWithSource<CreatorContact>>,
    pub(super) suggested_creator: Option<LicenseOrCreatorSuggestion>,
    pub(super) nixos_license_creator_source: Option<PackageLicenseAndCreatorSource>,
    pub(super) is_built_from_task_source: bool,
    pub(super) is_own_config_output: bool,
    pub(super) purl: Option<String>,
    pub(super) github_repository: Option<(String, String)>,
    pub(super) cpe: Option<String>,
    pub(super) source_url: Option<String>,
    pub(super) store_paths: Vec<String>,
    pub(super) files: Vec<PackageFile>,
    pub(super) file_places: Vec<FileLocation>,
}

pub(super) struct FileLocation {
    pub(super) output: usize,
    pub(super) question: String,
}

impl<'a> PackageDraft<'a> {
    pub(super) fn from_facts(facts: PackageFacts) -> Self {
        Self {
            facts,
            derivation: None,
            depends_on: BTreeSet::new(),
            build_depends_on: BTreeSet::new(),
            dependencies_known: false,
            uploaded_as_answer: false,
            uploaded_dependencies_incomplete: false,
            contents_question_unanswered: false,
            delivered: true,
            raises_questions: true,
            has_contents: false,
            removed: false,
        }
    }

    pub(super) fn dependency_indexes(&self) -> impl Iterator<Item = usize> {
        self.depends_on
            .iter()
            .chain(&self.build_depends_on)
            .copied()
    }

    pub(super) fn derivation_outputs(&self) -> &[&'a DerivationFacts] {
        self.derivation
            .as_ref()
            .map_or(&[], |derivation| &derivation.outputs)
    }

    pub(super) fn is_only_a_compiled_program(&self) -> bool {
        let outputs = self.derivation_outputs();
        let mut files = self.facts.files.iter();
        files.any(|file| file.compiler.is_some() || is_binary(file))
            && !(outputs.iter()).any(|output| output.has_links_to_other_packages)
    }

    pub(super) fn contains_binary_archive_or_unreadable(&self) -> bool {
        let mut files = self.facts.files.iter();
        files.any(|file| file.archive || is_binary(file))
            || self.derivation_outputs().iter().any(|output| {
                let mut files = output.files.iter();
                output.read_stopped_at_size_limit
                    || !output.skipped_files.is_empty()
                    || !output.static_packages.is_empty()
                    || !output.linked_libraries.is_empty()
                    || output.server_reads_static_libs
                    || files.any(|file| {
                        file.compiler.is_some() || has_vm_compiled_extension(&file.path)
                    })
            })
    }
}

impl PackageFacts {
    pub(super) fn known_version_text(&self) -> &str {
        self.version
            .as_ref()
            .map_or("", |version| version.value.as_str())
    }

    pub(super) fn clear_files_and_places(&mut self) {
        self.files.clear();
        self.file_places.clear();
    }
}

pub(super) enum PackageSource<'a> {
    LockFile { path: &'a str },
    UploadedSbom,
    Answer(&'a PackageFieldOverride),
    Derivation,
    GradientKnowledge,
}

impl PackageSource<'_> {
    fn list_values(&self) -> ValueSource {
        match self {
            Self::LockFile { path } => ValueSource::LockFile {
                path: (*path).to_owned(),
            },
            Self::UploadedSbom => ValueSource::UploadedSbom,
            Self::Answer(answer) => answer.source(),
            Self::Derivation => ValueSource::Derivation,
            Self::GradientKnowledge => ValueSource::GradientKnowledge,
        }
    }

    fn version(&self) -> ValueSource {
        match self {
            Self::GradientKnowledge => ValueSource::Derivation,
            _ => self.list_values(),
        }
    }

    fn manifest_values(&self, ecosystem: Option<&str>) -> ValueSource {
        let manifest = match (self, ecosystem) {
            (Self::LockFile { .. }, Some("cargo")) => "Cargo.toml",
            (Self::LockFile { .. }, Some("npm")) => "package.json",
            _ => return self.list_values(),
        };
        ValueSource::Manifest {
            path: manifest.to_owned(),
        }
    }

    fn license_source(&self, ecosystem: Option<&str>) -> ValueSource {
        match ecosystem {
            Some("cargo") => self.manifest_values(ecosystem),
            _ => self.list_values(),
        }
    }
}

pub(super) struct PackageList {
    pub(super) places: Arc<[String]>,
    pub(super) store_hash: String,
    pub(super) first_stored: DateTime<Utc>,
}

#[derive(Clone)]
pub(super) struct DerivationOutputs<'a> {
    pub(super) outputs: Vec<&'a DerivationFacts>,
}

impl<'a> DerivationOutputs<'a> {
    pub(super) fn package_name(&self) -> String {
        let pname = self.find_first_present(|output| {
            Some(output.pname.as_str()).filter(|name| !name.is_empty())
        });
        let name = pname.unwrap_or_else(|| {
            let (_, store_name) = split_store_path(&self.outputs[0].store_path);
            package_name_without_version(store_name, self.version())
        });
        strip_secrets_from_address(name)
    }

    pub(super) fn version(&self) -> Option<&'a str> {
        self.find_first_present(|output| {
            let version = output.version.as_deref();
            version.filter(|version| !version.is_empty())
        })
    }

    pub(super) fn nixpkgs_license(&self) -> &'a NixMetaLicense {
        self.find_first_present(|output| {
            (output.nix_license != NixMetaLicense::Missing).then_some(&output.nix_license)
        })
        .unwrap_or(&NixMetaLicense::Missing)
    }

    pub(super) fn is_built_from_task_source(&self) -> bool {
        let mut outputs = self.outputs.iter();
        outputs.any(|output| output.source_in_repository)
    }

    pub(super) fn find_matching_manifests(&self, input: &MergeSbomInput) -> Vec<&'a ManifestFile> {
        let name = self.package_name();
        let own_repository = input
            .release
            .as_ref()
            .filter(|_| self.is_built_from_task_source())
            .and_then(|release| release.repository.as_deref());
        let source_urls = self.outputs.iter().flat_map(|output| &output.source_urls);
        let owners: BTreeSet<String> = source_urls
            .map(String::as_str)
            .chain(own_repository)
            .filter_map(first_address_folder)
            .collect();
        let manifests = self
            .outputs
            .iter()
            .flat_map(|output| &output.source_root_manifests);
        manifests
            .filter(|manifest| {
                let manifest_name = manifest.package.name.as_deref();
                manifest_name
                    .is_some_and(|other| manifest_name_matches_package(other, &name, &owners))
            })
            .collect()
    }

    fn find_first_present<T>(&self, value: impl Fn(&'a DerivationFacts) -> Option<T>) -> Option<T> {
        self.outputs.iter().find_map(|output| value(output))
    }

    pub(super) fn key(&self) -> &'a str {
        output_group_key(self.outputs[0])
    }

    pub(super) fn shipped_outputs(&self) -> Self {
        let shipped = self.outputs.iter().copied();
        Self {
            outputs: shipped.filter(|output| output.shipped).collect(),
        }
    }

    fn is_own_config_output(&self) -> bool {
        let mut outputs = self.outputs.iter();
        let is_shipped = outputs.any(|output| output.shipped);
        is_shipped
            && self.outputs.iter().all(|output| {
                !output.has_own_pname
                    && !output.has_source
                    && !output.unreadable
                    && output.source_attributes.is_empty()
                    && output.nix_license == NixMetaLicense::Missing
                    && output.license_files.is_empty()
                    && output.homepage.is_none()
                    && output.source_urls.is_empty()
                    && output.cpe.is_none()
                    && output.purls.is_empty()
            })
    }
}

pub(super) fn output_group_key(output: &DerivationFacts) -> &str {
    output.drv_path.as_deref().unwrap_or(&output.store_path)
}

pub(super) fn group_facts_by_derivation(
    derivations: &[DerivationFacts],
) -> Vec<DerivationOutputs<'_>> {
    let mut groups: BTreeMap<&str, BTreeMap<&str, &DerivationFacts>> = BTreeMap::new();
    for output in derivations {
        groups
            .entry(output_group_key(output))
            .or_default()
            .insert(&output.store_path, output);
    }
    let mut groups: Vec<DerivationOutputs<'_>> = groups
        .into_values()
        .map(|outputs| DerivationOutputs {
            outputs: outputs.into_values().collect(),
        })
        .collect();
    groups.sort_by_key(|group| (&group.outputs[0].store_path, group.key()));
    groups
}

pub(super) fn collect_package_facts_from_outputs(
    package: &DerivationOutputs<'_>,
    input: &MergeSbomInput,
    patterns: &ExecutableArchivePatterns<'_>,
    source_values: &SourceValueLookup<'_>,
) -> PackageFacts {
    let store_path = &package.outputs[0].store_path;
    let (store_hash, _) = split_store_path(store_path);
    let name = package.package_name();
    let version = package.version().map(strip_secrets_from_address);
    let is_built_from_task_source = package.is_built_from_task_source();
    let source_url = package.find_first_present(|output| {
        output
            .source_urls
            .iter()
            .find_map(|address| strip_url_secrets(address))
    });
    let repository_and_commit = input
        .release
        .as_ref()
        .filter(|_| is_built_from_task_source)
        .and_then(|release| {
            source_address(release.repository.as_deref()?, release.commit.as_deref()?)
        });
    let homepage = package.find_first_present(|output| {
        let homepage = output.homepage.as_deref();
        homepage.filter(|_| output.copied_from_pname.is_none())
    });
    let suggested_creator = package.find_first_present(|output| {
        let contact = creator_from_homepage(output.homepage.as_deref()?)?;
        let pname = output.copied_from_pname.as_deref()?;
        Some(suggest_creator(&contact, &nixpkgs_package_label(pname)))
    });
    let source_values = (!is_built_from_task_source).then_some(source_values);
    let suggested_creator = suggested_creator.or_else(|| source_values?.creator(package));
    let github_repository = package
        .find_first_present(|output| {
            output
                .source_urls
                .iter()
                .find_map(|address| github_owner_and_repo(address))
        })
        .or_else(|| homepage.and_then(github_owner_and_repo));
    let manifests = package.find_matching_manifests(input);
    let creator_from_manifest = |contact_of: fn(&ManifestFile) -> Option<CreatorContact>| {
        manifests.iter().find_map(|manifest| {
            Some(ValueWithSource {
                value: contact_of(manifest)?,
                source: ValueSource::Manifest {
                    path: manifest.path.clone(),
                },
            })
        })
    };
    let author =
        |manifest: &ManifestFile| first_contact_author(manifest.package.author.as_deref()?);
    let repository_owner =
        |manifest: &ManifestFile| repository_owner_address(manifest.package.repository.as_deref()?);
    let creator = creator_from_manifest(author)
        .or_else(|| {
            package.find_first_present(|output| {
                let contact = output
                    .source_urls
                    .iter()
                    .find_map(|address| repository_owner_address(address))?;
                Some(ValueWithSource {
                    value: contact,
                    source: ValueSource::SourceUrl,
                })
            })
        })
        .or_else(|| creator_from_manifest(repository_owner))
        .or_else(|| {
            Some(ValueWithSource {
                value: creator_from_homepage(homepage?)?,
                source: ValueSource::Nixpkgs,
            })
        });
    let license_files = package
        .outputs
        .iter()
        .flat_map(|output| output.license_files.iter().cloned())
        .collect();
    let same_source_license = source_values.map(|values| values.license(package));
    let nixpkgs_license = match (package.nixpkgs_license(), &same_source_license) {
        (NixMetaLicense::Missing, Some(found)) => found,
        (own, _) => own,
    };
    let license = PackageLicense::from_metadata_and_files(
        nixpkgs_license,
        &manifests,
        license_files,
        &input.custom_licenses,
    );
    let has_own_values =
        is_built_from_task_source || license.has_declared_license() || creator.is_some();
    let nixos_license_creator_source = (!has_own_values)
        .then(|| {
            let address = package.find_first_present(|output| output.source_urls.first());
            lookup_package(&name, address.map(String::as_str))
        })
        .flatten();
    let mut files = Vec::new();
    let mut file_places = Vec::new();
    for (index, output) in package.outputs.iter().enumerate() {
        for file in keep_executables_and_archives(output, patterns) {
            file_places.push(FileLocation {
                output: index,
                question: file_question(output, &file.path),
            });
            files.push(absolute_store_path(&output.store_path, file));
        }
    }

    PackageFacts {
        answer_key: format!("nix:{name}"),
        ecosystem: None,
        name: ValueWithSource {
            value: name,
            source: ValueSource::Derivation,
        },
        version: version.clone().map(|value| ValueWithSource {
            value,
            source: ValueSource::Derivation,
        }),
        needs_version: false,
        current_texts: PackageCurrentTexts {
            version,
            version_places: package
                .outputs
                .iter()
                .map(|output| output.store_path.clone())
                .collect(),
            license: license.license_text(),
            ..Default::default()
        },
        first_stored: package
            .outputs
            .iter()
            .map(|output| output.first_stored)
            .min()
            .unwrap_or_default(),
        store_hash: store_hash.to_owned(),
        source_key: package
            .find_first_present(|output| {
                let sources: BTreeSet<&str> = output
                    .source_attributes
                    .values()
                    .map(String::as_str)
                    .collect();
                let sources = sources.into_iter().collect::<Vec<_>>().join("\n");
                (!sources.is_empty())
                    .then_some(sources)
                    .or_else(|| output.build_command_hash.clone())
            })
            .filter(|_| !is_built_from_task_source),
        declared_license: license.found.as_ref().map(|license| license.value.clone()),
        declared_license_suggestion: None,
        license,
        creator,
        suggested_creator,
        nixos_license_creator_source,
        is_built_from_task_source,
        is_own_config_output: package.is_own_config_output(),
        purl: package.find_first_present(|output| {
            output
                .purls
                .iter()
                .find_map(|purl| strip_qualifier_url_user(purl))
        }),
        github_repository,
        cpe: package.find_first_present(|output| escape_cpe_punctuation(output.cpe.as_deref()?)),
        source_url: repository_and_commit.or(source_url),
        store_paths: package
            .outputs
            .iter()
            .map(|output| output.store_path.clone())
            .collect(),
        files,
        file_places,
    }
}

pub(super) fn collect_package_facts(
    package: &LockFilePackage,
    has_no_versions: bool,
    source: &PackageSource<'_>,
    owner: &PackageList,
    custom_licenses: &[CustomLicense],
) -> PackageFacts {
    let ecosystem = package
        .ecosystem
        .as_deref()
        .filter(|name| is_plain_text(name));
    let name = strip_secrets_from_address(&package.name);
    let version = strip_secrets_from_address(&package.version);
    let license_source = source.license_source(ecosystem);
    let found_in = match &license_source {
        ValueSource::Manifest { path } | ValueSource::LockFile { path } => path.clone(),
        _ => name.clone(),
    };
    let license = PackageLicense::from_lock_entry(
        package.license.as_deref(),
        license_source,
        &found_in,
        package.license_files.clone(),
        custom_licenses,
    );
    let declared_license = package
        .declared_license
        .as_deref()
        .and_then(|text| parse_license_expression_from_source(text, custom_licenses));
    let repository = package.repository.as_deref();
    let source_url = package
        .source
        .as_deref()
        .filter(|address| !is_package_registry_index(address))
        .or(repository)
        .and_then(strip_url_secrets)
        .or_else(|| match ecosystem {
            Some("golang") if package.source.is_none() => repository_address_of_go_module(&name),
            _ => None,
        });
    let starts_with_domain = name
        .split('/')
        .next()
        .is_some_and(|host| host.contains('.'));
    let go_module = (ecosystem == Some("golang") && starts_with_domain).then_some(name.as_str());
    let go_module_parent = go_module.and_then(module_parent_path);
    let source_key = go_module_parent.map(|parent| format!("{parent}@{version}"));
    let go_module_creator = go_module_parent
        .or(go_module)
        .and_then(|address| creator_from_homepage(&format!("https://{address}")));
    let suggested_creator = go_module_creator
        .as_ref()
        .map(|contact| suggest_creator(contact, &found_in));
    let creator = package
        .author
        .as_deref()
        .and_then(first_contact_author)
        .or_else(|| repository.and_then(repository_owner_address))
        .or_else(|| go_module_creator.filter(|_| is_go_module_host(&name)))
        .or_else(|| package.source.as_deref().and_then(repository_owner_address));

    PackageFacts {
        answer_key: format!("{}:{name}", ecosystem.unwrap_or("generic")),
        ecosystem: ecosystem.map(str::to_owned),
        name: ValueWithSource {
            value: name,
            source: source.list_values(),
        },
        needs_version: version.is_empty() && !has_no_versions,
        current_texts: PackageCurrentTexts {
            version: Some(version.clone()).filter(|version| !version.is_empty()),
            version_places: Arc::clone(&owner.places),
            from_lock_or_list: true,
            license: license.license_text(),
            ..Default::default()
        },
        version: (!version.is_empty()).then(|| ValueWithSource {
            value: version,
            source: source.version(),
        }),
        first_stored: owner.first_stored,
        store_hash: owner.store_hash.clone(),
        source_key,
        declared_license_suggestion: package
            .declared_license
            .as_deref()
            .filter(|text| declared_license.is_none() && package.license.as_deref() != Some(text))
            .map(|text| suggestion_from_text_and_source(text, &found_in))
            .map(suggestion_with_spdx_id),
        declared_license: declared_license.or_else(|| match source {
            PackageSource::UploadedSbom => None,
            _ => license.found.as_ref().map(|license| license.value.clone()),
        }),
        license,
        creator: creator.map(|value| ValueWithSource {
            value,
            source: source.manifest_values(ecosystem),
        }),
        suggested_creator,
        nixos_license_creator_source: None,
        is_built_from_task_source: false,
        is_own_config_output: false,
        purl: package.purl.as_deref().and_then(strip_qualifier_url_user),
        github_repository: package
            .source
            .as_deref()
            .and_then(github_owner_and_repo)
            .or_else(|| match source {
                PackageSource::GradientKnowledge => None,
                _ => repository.and_then(github_owner_and_repo),
            }),
        cpe: package.cpe.as_deref().and_then(escape_cpe_punctuation),
        source_url,
        store_paths: Vec::new(),
        files: package
            .files
            .iter()
            .map(|file| PackageFile {
                path: strip_login_from_path(&file.path),
                download_url: file
                    .download_url
                    .as_deref()
                    .and_then(download_address_without_secrets),
                ..file.clone()
            })
            .collect(),
        file_places: Vec::new(),
    }
}

fn first_contact_author(authors: &str) -> Option<CreatorContact> {
    split_creator_contacts(authors).find_map(parse_creator_contact)
}

fn is_package_registry_index(address: &str) -> bool {
    clean_public_address(address)
        .is_some_and(|url| url.scheme().contains('+') && is_package_registry_host(&url))
}

fn absolute_store_path(store_path: &str, file: PackageFile) -> PackageFile {
    let path = match file.path.as_str() {
        "" => store_path.to_owned(),
        path => format!("{store_path}/{path}"),
    };
    PackageFile { path, ..file }
}

pub(super) fn package_name_without_version<'a>(name: &'a str, version: Option<&str>) -> &'a str {
    if let Some(name) = version
        .and_then(|version| name.strip_suffix(version)?.strip_suffix('-'))
        .filter(|name| !name.is_empty())
    {
        return name;
    }
    let version_start = name.match_indices('-').find(|(start, _)| {
        *start > 0 && name[start + 1..].starts_with(|c: char| c.is_ascii_digit())
    });
    version_start.map_or(name, |(start, _)| &name[..start])
}

pub(super) fn normalize_package_name(name: &str) -> String {
    name.trim_start_matches('@')
        .to_lowercase()
        .replace(['_', '.', '/'], "-")
}

fn manifest_name_matches_package(
    manifest_name: &str,
    package_name: &str,
    repository_owners: &BTreeSet<String>,
) -> bool {
    let package_name = normalize_package_name(package_name);
    if normalize_package_name(manifest_name) == package_name {
        return true;
    }
    manifest_name.rsplit_once('/').is_some_and(|(scope, name)| {
        normalize_package_name(name) == package_name
            && repository_owners.contains(&normalize_package_name(scope))
    })
}

fn first_address_folder(address: &str) -> Option<String> {
    let url = clean_public_address(address)?;
    let mut folders = url.path_segments()?.filter(|folder| !folder.is_empty());
    folders.next().map(normalize_package_name)
}

fn file_question(output: &DerivationFacts, path: &str) -> String {
    match path {
        "" => output_name(output).to_owned(),
        path => format!("{}/{path}", output_name(output)),
    }
}
