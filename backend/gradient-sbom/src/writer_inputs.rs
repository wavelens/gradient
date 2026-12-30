/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::answers::{AnswerField, PRODUCT_ANSWER_KEY, PackageCurrentTexts};
use crate::merge::{
    STORE_FOLDER, is_binary, last_path_part, split_store_path, store_path_of_file,
    top_level_packages, with_product_source,
};
use crate::model::{
    BillOfMaterials, CreatorContact, CustomLicense, Manufacturer, OpenQuestion, PackageFile,
    PackageOrFile, ProductRelease,
};
use gradient_lockfile_reader::address::{source_address, strip_url_secrets};

pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const SBOM_WRITER: &str = "Gradient";
const UNKNOWN_NAME: &str = "unknown";
const URI_PATH_ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/')
    .remove(b'+')
    .remove(b'=')
    .remove(b'@');

/// An SBOM of this size can take about 2 GB of memory on the server. The server can write at most two SBOMs at the same time. The text size is an estimate. Names, licenses and paths count toward the total, but the JSON syntax and field names around them don't. So the output file can exceed the maximum.
pub const MAX_SBOM_PACKAGE_FILE_LINK_COUNT: usize = 200_000;
pub const MAX_SBOM_FILE_TEXT_BYTE_COUNT: usize = 100 * BYTES_PER_MB;
const BYTES_PER_MB: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "The SBOM is too large for one file. It has {count} packages, files and dependencies (maximum {MAX_SBOM_PACKAGE_FILE_LINK_COUNT}) and {text_size_mb} MB of text (maximum {} MB). Select fewer packages for the product or split it into several products.",
    MAX_SBOM_FILE_TEXT_BYTE_COUNT / BYTES_PER_MB
)]
pub struct SbomTooLargeError {
    count: usize,
    text_size_mb: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentFields {
    pub serial: Uuid,
    pub document_version: u32,
    pub created: DateTime<Utc>,
    pub draft: bool,
    pub reason_for_missing: Option<String>,
    pub exchange_reason: Option<String>,
    pub server_version: String,
}

impl DocumentFields {
    pub(crate) fn created_utc(&self) -> String {
        self.created.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListCompleteness {
    Complete,
    Incomplete,
    Unknown,
}

#[derive(Debug, Clone)]
pub(crate) struct DependencyList {
    pub packages: Vec<usize>,
    pub build_only_packages: Vec<usize>,
    pub completeness: ListCompleteness,
}

pub(crate) struct DocumentPackages<'a> {
    pub packages: Vec<WrittenPackage<'a>>,
    pub main: usize,
    pub is_complete: bool,
}

struct DependencyListCompleteness<'a> {
    with_unknown_contents: HashSet<&'a str>,
    is_main_complete: bool,
}

impl<'a> DependencyListCompleteness<'a> {
    fn new(bom: &'a BillOfMaterials) -> Self {
        let with_unknown_contents: HashSet<&str> = bom
            .questions
            .iter()
            .filter(|question| {
                matches!(
                    question.field,
                    AnswerField::Contents | AnswerField::AddedPackages
                )
            })
            .flat_map(OpenQuestion::asked_package_ids)
            .collect();
        Self {
            is_main_complete: bom.closure_known
                && !with_unknown_contents.contains(PRODUCT_ANSWER_KEY),
            with_unknown_contents,
        }
    }

    fn of_package(&self, package: &PackageOrFile, is_main: bool) -> ListCompleteness {
        let has_gap = self.with_unknown_contents.contains(package.id.as_str())
            || is_main && !self.is_main_complete;
        match (has_gap, package.dependencies_known) {
            (true, _) => ListCompleteness::Incomplete,
            (false, true) => ListCompleteness::Complete,
            (false, false) => ListCompleteness::Unknown,
        }
    }
}

impl BillOfMaterials {
    pub fn unknown_dependency_package_ids(&self) -> HashSet<&str> {
        let main = only_root_package_position(self);
        let completeness = DependencyListCompleteness::new(self);
        let packages = self.packages.iter().enumerate();
        packages
            .filter(|(position, package)| {
                completeness.of_package(package, Some(*position) == main)
                    == ListCompleteness::Unknown
            })
            .map(|(_, package)| package.id.as_str())
            .collect()
    }
}

fn only_root_package_position(bom: &BillOfMaterials) -> Option<usize> {
    match (&bom.product, bom.roots.as_slice()) {
        (None, [root]) => bom.packages.iter().position(|package| package.id == *root),
        _ => None,
    }
}

pub(crate) struct WrittenPackage<'a> {
    pub id: String,
    pub package: Cow<'a, PackageOrFile>,
    pub dependencies: DependencyList,
    pub files: Vec<DocumentFile<'a>>,
    pub files_completeness: ListCompleteness,
}

pub(crate) struct DocumentFile<'a> {
    pub id: String,
    pub file: &'a PackageFile,
    pub name: &'a str,
    pub dependencies: DependencyList,
}

impl<'a> DocumentPackages<'a> {
    pub(crate) fn new(bom: &'a BillOfMaterials) -> Result<Self, SbomTooLargeError> {
        let mut packages: Vec<Cow<'a, PackageOrFile>> =
            bom.packages.iter().map(Cow::Borrowed).collect();
        let only_root = only_root_package_position(bom);
        let main = only_root.unwrap_or(packages.len());
        if only_root.is_none() {
            packages.push(Cow::Owned(main_component(bom)));
        }

        let completeness = DependencyListCompleteness::new(bom);
        let mut dependencies = dependencies_and_completeness(bom, &packages, main, &completeness);
        link_unreachable_packages(&mut dependencies, &packages, main);
        check_size(&packages, &dependencies, &bom.custom_licenses)?;
        let package_by_store_path: HashMap<&str, usize> = (0..bom.packages.len())
            .flat_map(|position| {
                let paths = bom.packages[position].store_paths.iter();
                paths.map(move |path| (path.as_str(), position))
            })
            .collect();
        let mut used_ids = HashMap::new();
        let ids: Vec<String> = packages
            .iter()
            .map(|package| unused_id(&mut used_ids, package.id.clone()))
            .collect();
        let mut files: Vec<Vec<DocumentFile<'a>>> = bom
            .packages
            .iter()
            .enumerate()
            .map(|(position, package)| {
                let files = package.files.iter().filter(|_| package.delivered);
                files
                    .map(|file| DocumentFile {
                        id: unused_id(&mut used_ids, format!("{}#{}", ids[position], file.path)),
                        file,
                        name: file_name_without_hash(&file.path),
                        dependencies: dependencies_for_file(
                            file,
                            position,
                            dependencies[position].completeness,
                            &package_by_store_path,
                        ),
                    })
                    .collect()
            })
            .collect();
        files.resize_with(packages.len(), Vec::new);

        let packages = ids
            .into_iter()
            .zip(packages)
            .zip(dependencies)
            .zip(files)
            .map(|(((id, package), dependencies), files)| WrittenPackage {
                id,
                files_completeness: match completeness
                    .with_unknown_contents
                    .contains(package.id.as_str())
                {
                    true => ListCompleteness::Incomplete,
                    false => ListCompleteness::Complete,
                },
                package,
                dependencies,
                files,
            })
            .collect();
        Ok(Self {
            packages,
            main,
            is_complete: bom.questions.is_empty() && bom.closure_known,
        })
    }
}

fn check_size(
    packages: &[Cow<'_, PackageOrFile>],
    dependencies: &[DependencyList],
    custom_licenses: &[CustomLicense],
) -> Result<(), SbomTooLargeError> {
    let files = packages.iter().filter(|package| package.delivered);
    let files: usize = files.map(|package| package.files.len()).sum();
    let links = dependencies.iter();
    let links: usize = links
        .map(|list| list.packages.len() + list.build_only_packages.len())
        .sum();
    let count = packages.len() + files + links;
    let text = sbom_text_bytes(packages, dependencies, custom_licenses);
    match count <= MAX_SBOM_PACKAGE_FILE_LINK_COUNT && text <= MAX_SBOM_FILE_TEXT_BYTE_COUNT {
        true => Ok(()),
        false => Err(SbomTooLargeError {
            count,
            text_size_mb: text.div_ceil(BYTES_PER_MB),
        }),
    }
}

fn sbom_text_bytes(
    packages: &[Cow<'_, PackageOrFile>],
    dependencies: &[DependencyList],
    custom_licenses: &[CustomLicense],
) -> usize {
    let optional = |text: &Option<String>| text.as_ref().map_or(0, String::len);
    let of_packages = packages.iter().map(|package| {
        let files = package.files.iter().filter(|_| package.delivered);
        let files = files.map(|file| {
            repeated_package_text_bytes(package)
                + file.path.len()
                + optional(&file.sha512)
                + optional(&file.download_url)
        });
        let store_paths = package.store_paths.iter().map(String::len);
        repeated_package_text_bytes(package)
            + optional(&package.purl)
            + optional(&package.cpe)
            + optional(&package.source_url)
            + store_paths.sum::<usize>()
            + files.sum::<usize>()
    });
    let links = dependencies.iter().flat_map(|list| {
        let linked = list.packages.iter().chain(&list.build_only_packages);
        linked.map(|&package| packages[package].id.len())
    });
    let licenses = custom_licenses.iter();
    let licenses =
        licenses.map(|license| license.license_ref.len() + license.name.len() + license.text.len());
    of_packages.sum::<usize>() + links.sum::<usize>() + licenses.sum::<usize>()
}

fn repeated_package_text_bytes(package: &PackageOrFile) -> usize {
    let version = package.version.as_ref();
    let creator = package.creator.as_ref().map(|creator| &creator.value);
    let name_of_creator = creator.and_then(|creator| creator.name.as_ref());
    let license = package.license.as_ref().map(|license| &license.value);
    let licenses = license.into_iter().chain(&package.declared_license);
    package.id.len()
        + package.name.value.len()
        + version.map_or(0, |version| version.value.len())
        + creator.map_or(0, |creator| creator.email_or_url.len())
        + name_of_creator.map_or(0, String::len)
        + licenses
            .map(|license| license.to_string().len())
            .sum::<usize>()
}

fn main_component(bom: &BillOfMaterials) -> PackageOrFile {
    let names_of_roots = || {
        let roots: HashSet<&str> = bom.roots.iter().map(String::as_str).collect();
        let packages = bom.packages.iter();
        let names: Vec<&str> = packages
            .filter(|package| roots.contains(package.id.as_str()))
            .map(|package| package.name.value.as_str())
            .collect();
        match names.is_empty() {
            true => UNKNOWN_NAME.to_owned(),
            false => names.join(", "),
        }
    };
    let product = bom.product.as_ref();
    let release = bom.release.as_ref();
    PackageOrFile {
        id: PRODUCT_ANSWER_KEY.to_owned(),
        answer_key: PRODUCT_ANSWER_KEY.to_owned(),
        name: with_product_source(
            product.map_or_else(names_of_roots, |product| product.name.clone()),
        ),
        version: release
            .and_then(|release| release.version.clone())
            .map(with_product_source),
        creator: bom.manufacturer.as_ref().map(|manufacturer| {
            with_product_source(CreatorContact {
                name: Some(manufacturer.name.clone()),
                email_or_url: manufacturer.contact.clone(),
            })
        }),
        declared_license: None,
        license: product
            .and_then(|product| product.license.clone())
            .map(with_product_source),
        purl: None,
        cpe: None,
        source_url: release.and_then(source_code_address),
        store_paths: Vec::new(),
        files: Vec::new(),
        license_files: Vec::new(),
        depends_on: bom.roots.clone(),
        dependencies_known: true,
        uploaded_dependencies_incomplete: false,
        delivered: true,
        build_only: false,
        current_texts: PackageCurrentTexts::default(),
    }
}

fn source_code_address(release: &ProductRelease) -> Option<String> {
    let repository = release.repository.as_deref()?;
    let commit = release.commit.as_deref().unwrap_or_default();
    source_address(repository, commit).or_else(|| strip_url_secrets(repository))
}

fn dependencies_and_completeness(
    bom: &BillOfMaterials,
    packages: &[Cow<'_, PackageOrFile>],
    main: usize,
    completeness: &DependencyListCompleteness<'_>,
) -> Vec<DependencyList> {
    let positions: HashMap<&str, usize> = (0..bom.packages.len())
        .map(|position| (bom.packages[position].id.as_str(), position))
        .collect();
    let lists = packages.iter().enumerate().map(|(position, package)| {
        let needed: BTreeSet<usize> = package
            .depends_on
            .iter()
            .filter_map(|id| positions.get(id.as_str()).copied())
            .filter(|&needed| needed != position)
            .collect();
        let (build_only_packages, needed) = needed
            .into_iter()
            .partition(|&needed| packages[needed].build_only);
        DependencyList {
            packages: needed,
            build_only_packages,
            completeness: completeness.of_package(package, position == main),
        }
    });
    lists.collect()
}

fn dependencies_for_file(
    file: &PackageFile,
    package: usize,
    package_completeness: ListCompleteness,
    package_by_store_path: &HashMap<&str, usize>,
) -> DependencyList {
    if is_binary(file) {
        return DependencyList {
            packages: vec![package],
            build_only_packages: Vec::new(),
            completeness: package_completeness,
        };
    }
    let interpreter = file.interpreter.as_deref().unwrap_or_default();
    let package = package_by_store_path.get(store_path_of_file(interpreter));
    DependencyList {
        packages: package.copied().into_iter().collect(),
        build_only_packages: Vec::new(),
        completeness: ListCompleteness::Unknown,
    }
}

fn link_unreachable_packages(
    dependencies: &mut [DependencyList],
    packages: &[Cow<'_, PackageOrFile>],
    main: usize,
) {
    let is_linked = |package: &usize| *package != main && !packages[*package].build_only;
    let without_main: Vec<Vec<usize>> = dependencies
        .iter()
        .zip(packages)
        .map(|(list, package)| {
            let needed = list.packages.iter().copied();
            let needed = needed.filter(|_| !package.build_only);
            needed.filter(is_linked).collect()
        })
        .collect();
    let unreachable = top_level_packages(&without_main)
        .into_iter()
        .filter(is_linked);
    let needed = &mut dependencies[main].packages;
    needed.extend(unreachable);
    needed.sort_unstable();
}

fn unused_id(used: &mut HashMap<String, usize>, wanted: String) -> String {
    let Some(&uses) = used.get(&wanted) else {
        used.insert(wanted.clone(), 1);
        return wanted;
    };
    let mut number = uses + 1;
    while used.contains_key(&format!("{wanted}-{number}")) {
        number += 1;
    }
    let id = format!("{wanted}-{number}");
    used.insert(wanted, number);
    used.insert(id.clone(), 1);
    id
}

fn file_name_without_hash(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    match path.starts_with(STORE_FOLDER) && store_path_of_file(path) == path {
        true => split_store_path(path).1,
        false => last_path_part(path),
    }
}

pub(crate) fn file_uri(file: &PackageFile) -> Option<String> {
    if let Some(address) = &file.download_url {
        return Some(percent_encode_uri(address));
    }
    let path = file.path.trim_end_matches('/');
    path.starts_with(STORE_FOLDER)
        .then(|| format!("nix-store:{}", percent_encode_path_for_uri(path)))
}

fn percent_encode_path_for_uri(path: &str) -> String {
    utf8_percent_encode(path, URI_PATH_ENCODED).to_string()
}

pub(crate) fn percent_encode_uri(address: &str) -> String {
    let address = address.trim();
    let Ok(url) = Url::parse(address) else {
        return percent_encode_path_for_uri(address);
    };
    let is_plain = |byte: u8| byte.is_ascii_graphic() && byte != b'\\';
    let address = match address.bytes().all(is_plain) {
        true => address,
        false => url.as_str(),
    };
    let (host_start, host_end) = address.find("://").map_or((0, 0), |scheme_end| {
        let start = scheme_end + 3;
        let path = address[start..].find(['/', '?', '#']);
        let end = path.map_or(address.len(), |path| start + path);
        let login_end = address[start..end].rfind('@');
        (
            login_end.map_or(start, |login_end| start + login_end + 1),
            end,
        )
    });
    let mut has_fragment = false;
    let mut encoded = String::with_capacity(address.len());
    for (start, character) in address.char_indices() {
        let is_allowed = match character {
            '%' => address
                .get(start + 1..start + 3)
                .is_some_and(|code| code.bytes().all(|byte| byte.is_ascii_hexdigit())),
            '#' => !std::mem::replace(&mut has_fragment, true),
            '[' | ']' => (host_start..host_end).contains(&start),
            '@' => start + 1 >= host_start,
            _ => character.is_ascii_alphanumeric() || "-._~:/?@!$&'()*+,;=".contains(character),
        };
        if is_allowed {
            encoded.push(character);
        } else {
            let mut bytes = [0; 4];
            let text = character.encode_utf8(&mut bytes);
            encoded.extend(utf8_percent_encode(text, NON_ALPHANUMERIC));
        }
    }
    encoded
}

pub(crate) fn security_txt_url(manufacturer: Option<&Manufacturer>) -> Option<String> {
    let contact = manufacturer?.security_contact.as_deref()?;
    let url = Url::parse(contact).ok()?;
    let is_security_txt =
        matches!(url.scheme(), "http" | "https") && url.path().ends_with("/security.txt");
    is_security_txt.then(|| percent_encode_uri(url.as_str()))
}
