/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};

use super::creator::{creator_from_download_address, creator_from_homepage, suggest_creator};
use super::license::nixpkgs_package_label;
use super::packages::DerivationOutputs;
use crate::address::resolve_mirror_address;
use crate::input::DerivationFacts;
use crate::{LicenseOrCreatorSuggestion, NixMetaLicense};

const SOURCE_ADDRESS: &str = "download address of the source";

pub(super) struct SourceValueLookup<'a> {
    by_address: HashMap<String, Vec<&'a DerivationFacts>>,
    by_address_without_version: HashMap<String, Vec<&'a DerivationFacts>>,
    by_store_path: HashMap<&'a str, &'a DerivationFacts>,
}

impl<'a> SourceValueLookup<'a> {
    pub(super) fn new(derivations: &'a [DerivationFacts]) -> Self {
        let mut lookup = Self {
            by_address: HashMap::new(),
            by_address_without_version: HashMap::new(),
            by_store_path: HashMap::new(),
        };
        for package in derivations.iter().filter(|package| {
            package.copied_from_pname.is_none()
                && !package.source_in_repository
                && !package.pname.is_empty()
                && (license_text(package).is_some() || package.homepage.is_some())
        }) {
            lookup.by_store_path.insert(&package.store_path, package);
            let Some(address) = source_download_address(package) else {
                continue;
            };
            if let Some(address) = replace_version_with_star(&address, package.version.as_deref()) {
                let same_project = lookup.by_address_without_version.entry(address);
                same_project.or_default().push(package);
            }
            lookup.by_address.entry(address).or_default().push(package);
        }
        lookup
    }

    pub(super) fn license(&self, package: &DerivationOutputs<'_>) -> NixMetaLicense {
        let same_address = self.packages_with_same_source(package);
        let licenses: BTreeSet<String> = same_address
            .iter()
            .filter_map(|other| license_text(other))
            .collect();
        let source = package
            .outputs
            .first()
            .and_then(|output| source_store_path(output));
        let same_source = same_address.into_iter().find(|other| {
            let mut outputs = package.outputs.iter();
            license_text(other).is_some()
                && (outputs
                    .all(|output| output.only_linked_package.as_ref() == Some(&other.store_path))
                    || source.is_some()
                        && source == source_store_path(other)
                        && license_files_match_stated_license(package, &other.nix_license))
        });
        match (Vec::from_iter(licenses).as_slice(), same_source) {
            ([license], Some(other)) => NixMetaLicense::SuggestedFromPackage {
                license: license.clone(),
                pname: other.pname.clone(),
            },
            _ => NixMetaLicense::Missing,
        }
    }

    pub(super) fn creator(
        &self,
        package: &DerivationOutputs<'_>,
    ) -> Option<LicenseOrCreatorSuggestion> {
        let output = package.outputs.first()?;
        let address = source_download_address(output);
        let same_project = || {
            let address = replace_version_with_star(address.as_deref()?, package.version())?;
            homepage_suggestion(self.by_address_without_version.get(&address)?)
        };
        let from_address = || {
            let contact = creator_from_download_address(address.as_deref()?)?;
            Some(suggest_creator(&contact, SOURCE_ADDRESS))
        };
        homepage_suggestion(&self.packages_with_same_source(package))
            .or_else(same_project)
            .or_else(from_address)
    }

    fn packages_with_same_source(
        &self,
        package: &DerivationOutputs<'_>,
    ) -> Vec<&'a DerivationFacts> {
        let Some(output) = package.outputs.first() else {
            return Vec::new();
        };
        if let Some(address) = source_download_address(output) {
            return self.by_address.get(&address).cloned().unwrap_or_default();
        }
        let linked: Option<BTreeSet<&str>> = (package.outputs.iter())
            .map(|output| output.only_linked_package.as_deref())
            .collect();
        let linked = Vec::from_iter(linked.unwrap_or_default());
        match linked.as_slice() {
            [target] => self
                .by_store_path
                .get(target)
                .copied()
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }
}

fn homepage_suggestion(packages: &[&DerivationFacts]) -> Option<LicenseOrCreatorSuggestion> {
    let first = packages.first()?;
    let homepage = first.homepage.as_deref()?;
    let is_shared = (packages.iter()).all(|package| package.homepage.as_deref() == Some(homepage));
    let contact = creator_from_homepage(homepage).filter(|_| is_shared)?;
    let found_in = nixpkgs_package_label(&first.pname);
    Some(suggest_creator(&contact, &found_in))
}

pub(super) fn source_store_path(package: &DerivationFacts) -> Option<&str> {
    package.source_attributes.get("src").map(String::as_str)
}

fn license_files_match_stated_license(
    package: &DerivationOutputs<'_>,
    stated: &NixMetaLicense,
) -> bool {
    let (NixMetaLicense::Expression(stated) | NixMetaLicense::LicenseList(stated)) = stated else {
        return false;
    };
    let mut outputs = package.outputs.iter();
    let Some(in_source) = outputs.find_map(|output| output.source_tree_license_files.as_ref())
    else {
        return false;
    };
    let shipped = package.outputs.iter();
    let shipped = shipped.flat_map(|output| &output.license_files);
    let mut files = in_source.iter().chain(shipped).peekable();
    files.peek().is_some()
        && files.all(|file| {
            let detected = file.detected.as_ref();
            detected.is_some_and(|(license, _)| stated.contains_all_licenses_of(license))
        })
}

fn license_text(package: &DerivationFacts) -> Option<String> {
    match &package.nix_license {
        NixMetaLicense::Expression(license) | NixMetaLicense::LicenseList(license) => {
            Some(license.to_string())
        }
        NixMetaLicense::NameOnly(name) => Some(name.clone()),
        NixMetaLicense::SuggestedFromPackage { .. } | NixMetaLicense::Missing => None,
    }
}

fn source_download_address(package: &DerivationFacts) -> Option<String> {
    let mut addresses = package.derivation_source_urls.iter();
    let evaluated = || package.source_urls.first().cloned();
    match addresses.next() {
        Some(address) => resolve_mirror_address(address),
        None => evaluated(),
    }
}

fn replace_version_with_star(address: &str, version: Option<&str>) -> Option<String> {
    let version = version.filter(|version| version.contains('.'))?;
    let (folders, file_name) = address.rsplit_once('/')?;
    let (before, after) = file_name.split_once(version)?;
    let is_part_of_number = |text: Option<char>| text.is_some_and(|c| c.is_ascii_digit());
    if is_part_of_number(before.chars().last()) || is_part_of_number(after.chars().next()) {
        return None;
    }
    let folders = folders.split('/').map(|folder| {
        let number = folder.strip_prefix('v').unwrap_or(folder);
        let number = number.strip_suffix(".x").unwrap_or(number);
        let is_version = (version.strip_prefix(number))
            .is_some_and(|rest| !number.is_empty() && (rest.is_empty() || rest.starts_with('.')));
        if is_version { "*" } else { folder }
    });
    let folders: Vec<&str> = folders.collect();
    Some(format!("{}/{before}*{after}", folders.join("/")))
}
