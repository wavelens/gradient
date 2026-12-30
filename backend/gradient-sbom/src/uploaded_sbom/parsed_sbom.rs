/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::mem;

use super::shorten_sbom_text::text_exceeds_limit;
use super::{MAX_NAME_LENGTH, ProductNameVersion, SupplierSbom};
use crate::input::{LockFilePackage, LockFileReadResult};
use crate::model::PackageFile;

const MAX_COMPONENTS: usize = 100_000;
const MAX_COPIED_BYTES: usize = 64 * 1024 * 1024;
const BYTES_PER_STEP: usize = 32;
const UNLISTED_PACKAGES: &str = "packages that the SBOM does not list";
const UNPACKAGED_FILES: &str = "files that the SBOM does not assign to a package";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComponentKind {
    #[default]
    Package,
    PackageOrFile,
    File,
}

#[derive(Debug, Default)]
pub(super) struct SbomComponent {
    pub(super) package: LockFilePackage,
    pub(super) file: Option<PackageFile>,
    pub(super) kind: ComponentKind,
    pub(super) is_development_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkKind {
    Contains,
    DependsOn,
    OptionallyDependsOn,
}

#[derive(Debug, Default)]
struct ComponentWithLinks {
    component: SbomComponent,
    links: Vec<(LinkKind, usize)>,
    container: Option<usize>,
    missing_dependencies: Vec<String>,
    lists_all_dependencies: Option<bool>,
    is_source_of_other: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdTarget {
    Component(usize),
    Ambiguous,
    NoPackage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComponentAppearance {
    Package,
    PartOfContainer,
    NoPackage,
    NotDelivered,
}

#[derive(Debug)]
struct ConversionLimit {
    remaining_bytes: usize,
}

impl Default for ConversionLimit {
    fn default() -> Self {
        Self {
            remaining_bytes: MAX_COPIED_BYTES,
        }
    }
}

impl ConversionLimit {
    fn use_bytes(&mut self, bytes: usize) -> Result<(), String> {
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(bytes)
            .ok_or("the components of the file have too many links or too long texts")?;
        Ok(())
    }

    fn use_steps(&mut self, steps: usize) -> Result<(), String> {
        self.use_bytes(BYTES_PER_STEP * steps)
    }
}

#[derive(Debug, Default)]
pub(super) struct SbomComponents {
    components: Vec<ComponentWithLinks>,
    components_read: usize,
    ids: HashMap<String, IdTarget>,
    primary: Option<usize>,
    missing_dependencies: Vec<String>,
    dependencies_incomplete: bool,
    dependencies_completeness_stated: bool,
    limit: ConversionLimit,
}

impl SbomComponents {
    pub(super) fn add(
        &mut self,
        id: Option<&str>,
        mut component: SbomComponent,
    ) -> Result<usize, String> {
        self.components_read += 1;
        if component.package.name.is_empty() {
            let position = self.components_read;
            let component = id.map_or(position.to_string(), |id| {
                let characters = id.chars().filter(|character| !character.is_control());
                let id: String = characters.take(MAX_NAME_LENGTH).collect();
                format!("\"{id}\"")
            });
            return Err(format!("component {component} has no name"));
        }
        if self.components.len() >= MAX_COMPONENTS {
            return Err("the file has too many components".to_owned());
        }
        clear_shortened_addresses(&mut component);
        self.limit.use_bytes(text_bytes(&component.package))?;
        let index = self.components.len();
        match id.map(|id| self.ids.entry(id.to_owned())) {
            None => {}
            Some(Entry::Vacant(entry)) => {
                entry.insert(IdTarget::Component(index));
            }
            Some(Entry::Occupied(mut entry)) => {
                if let IdTarget::Component(known) = *entry.get()
                    && let known_component = &mut self.components[known].component
                    && has_same_name_and_version(&known_component.package, &component.package)
                {
                    fill_missing_values(known_component, component);
                    return Ok(known);
                }
                entry.insert(IdTarget::Ambiguous);
            }
        }
        self.components.push(ComponentWithLinks {
            component,
            ..ComponentWithLinks::default()
        });
        Ok(index)
    }

    pub(super) fn use_steps(&mut self, steps: usize) -> Result<(), String> {
        self.limit.use_steps(steps)
    }

    pub(super) fn add_id_without_package(&mut self, id: &str) {
        self.ids
            .entry(id.to_owned())
            .and_modify(|target| *target = IdTarget::Ambiguous)
            .or_insert(IdTarget::NoPackage);
    }

    pub(super) fn component(&mut self, id: &str) -> Option<&mut SbomComponent> {
        let index = self.index_of(id)?;
        Some(&mut self.components[index].component)
    }

    pub(super) fn is_file_without_package(&self, id: &str) -> bool {
        let index = self.index_of(id);
        index.is_some_and(|index| is_only_file(&self.components[index].component))
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        match self.ids.get(id)? {
            IdTarget::Component(index) => Some(*index),
            IdTarget::Ambiguous | IdTarget::NoPackage => None,
        }
    }

    pub(super) fn set_primary(&mut self, index: usize) {
        self.primary.get_or_insert(index);
    }

    pub(super) fn set_primary_id(&mut self, id: &str) {
        self.require_id(id);
        if let Some(index) = self.index_of(id) {
            self.set_primary(index);
        }
    }

    pub(super) fn link_ids<'t>(
        &mut self,
        from: &str,
        kind: LinkKind,
        targets: impl IntoIterator<Item = &'t str>,
    ) -> Result<(), String> {
        let mut targets = targets.into_iter().peekable();
        if targets.peek().is_none() {
            return Ok(());
        }
        let source = match self.ids.get(from) {
            Some(IdTarget::Component(index)) => *index,
            Some(IdTarget::NoPackage) => return Ok(()),
            Some(IdTarget::Ambiguous) | None => {
                self.limit.use_bytes(from.len())?;
                self.missing_dependencies.push(from.to_owned());
                return Ok(());
            }
        };
        for to in targets {
            match self.ids.get(to) {
                Some(IdTarget::Component(target)) => self.link_components(source, kind, *target),
                Some(IdTarget::NoPackage) => {}
                Some(IdTarget::Ambiguous) | None => {
                    if kind != LinkKind::OptionallyDependsOn {
                        self.limit.use_bytes(to.len())?;
                        let missing = &mut self.components[source].missing_dependencies;
                        missing.push(to.to_owned());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn link_components(&mut self, from: usize, kind: LinkKind, to: usize) {
        if from == to {
            return;
        }
        self.components[from].links.push((kind, to));
        if kind == LinkKind::Contains {
            self.components[to].container.get_or_insert(from);
        }
    }

    pub(super) fn require_id(&mut self, id: &str) {
        let is_ambiguous = self.ids.get(id) == Some(&IdTarget::Ambiguous);
        if is_ambiguous || !self.ids.contains_key(id) {
            self.missing_dependencies.push(id.to_owned());
        }
    }

    pub(super) fn set_dependencies_complete(&mut self, id: &str, is_complete: bool) {
        if let Some(index) = self.index_of(id) {
            let lists_all = &mut self.components[index].lists_all_dependencies;
            *lists_all = Some(lists_all.unwrap_or(true) && is_complete);
        }
    }

    fn lists_all_dependencies(&self, index: usize) -> bool {
        self.components[index].lists_all_dependencies == Some(true)
    }

    pub(super) fn set_completeness_statement(&mut self, id: &str, is_complete: bool) {
        match self.ids.get(id) {
            Some(IdTarget::Component(_)) => self.dependencies_completeness_stated = true,
            Some(IdTarget::NoPackage) => {}
            Some(IdTarget::Ambiguous) | None => self.dependencies_incomplete |= !is_complete,
        }
    }

    pub(super) fn mark_unstated_dependencies_complete(&mut self) {
        self.dependencies_completeness_stated = true;
        for component in &mut self.components {
            component.lists_all_dependencies.get_or_insert(true);
        }
    }

    pub(super) fn mark_all_dependencies_incomplete(&mut self) {
        self.dependencies_incomplete = true;
    }

    pub(super) fn mark_incomplete(&mut self, id: Option<&str>) {
        let missing = match id.and_then(|id| self.ids.get(id)) {
            Some(IdTarget::Component(index)) => &mut self.components[*index].missing_dependencies,
            Some(IdTarget::NoPackage) => return,
            Some(IdTarget::Ambiguous) | None => &mut self.missing_dependencies,
        };
        missing.push(UNLISTED_PACKAGES.to_owned());
    }

    pub(super) fn set_source_of<'t>(
        &mut self,
        source: &str,
        built_packages: impl IntoIterator<Item = &'t str>,
    ) -> Result<(), String> {
        let Some(source) = self.index_of(source) else {
            return Ok(());
        };
        for built in built_packages {
            let Some(built) = self.index_of(built) else {
                continue;
            };
            let is_other_source = self.components[built].is_source_of_other;
            if source == built
                || (is_other_source && !is_only_file(&self.components[source].component))
            {
                continue;
            }
            self.components[source].is_source_of_other = true;
            if let Some(address) = &self.components[source].component.package.source {
                self.limit.use_bytes(address.len())?;
                self.components[built].component.package.source = Some(address.clone());
            }
        }
        Ok(())
    }

    fn supplier_product_name_and_version(&self) -> Option<ProductNameVersion> {
        let primary = &self.components[self.primary?].component;
        let package = &primary.package;
        (!is_only_file(primary)).then(|| ProductNameVersion {
            name: package.name.clone(),
            version: Some(package.version.clone()).filter(|version| !version.is_empty()),
        })
    }

    pub(super) fn into_read_result(mut self) -> Result<SupplierSbom, String> {
        let product = self.supplier_product_name_and_version();
        self.attach_uncontained_files();
        let mut limit = mem::take(&mut self.limit);
        let appearances = self.appearances();
        let owners = self.owners(&appearances);
        let mut groups_of_equal_packages: Vec<Vec<usize>> = Vec::new();
        let mut positions = HashMap::new();
        for (index, component) in self.components.iter().enumerate() {
            if appearances[index] == ComponentAppearance::Package {
                match positions.entry(package_values(&component.component.package)) {
                    Entry::Vacant(entry) => {
                        entry.insert(groups_of_equal_packages.len());
                        groups_of_equal_packages.push(vec![index]);
                    }
                    Entry::Occupied(entry) => {
                        groups_of_equal_packages[*entry.get()].push(index);
                    }
                }
            }
        }
        if groups_of_equal_packages.is_empty() {
            let components = self.components.iter();
            let mut packages = components
                .filter(|component| !is_only_file(&component.component))
                .peekable();
            let has_packages = packages.peek().is_some();
            let reason = if has_packages && packages.all(|package| package.is_source_of_other) {
                "the file lists only source packages"
            } else {
                "the file lists no packages"
            };
            return Err(reason.to_owned());
        }
        let mut packages = Vec::with_capacity(groups_of_equal_packages.len());
        for indexes in groups_of_equal_packages {
            let (package, has_missing_dependencies) =
                self.package(&indexes, &appearances, &owners, &mut limit)?;
            let mut indexes = indexes.into_iter();
            packages.push(LockFilePackage {
                dependencies_incomplete: has_missing_dependencies
                    || !indexes.all(|index| self.lists_all_dependencies(index)),
                ..package
            });
        }
        let main_component_is_package = self
            .primary
            .is_some_and(|primary| appearances[primary] == ComponentAppearance::Package);
        let main_dependencies_incomplete = !main_component_is_package
            && (self.dependencies_incomplete
                || self
                    .primary
                    .is_some_and(|primary| !self.lists_all_dependencies(primary)));
        let every_package_is_complete = || {
            let mut packages = packages.iter();
            !main_dependencies_incomplete
                && packages.all(|package| !package.dependencies_incomplete)
        };
        let records_dependencies = !self.dependencies_incomplete
            && (self.dependencies_completeness_stated || every_package_is_complete());
        for package in &mut packages {
            package.dependencies_incomplete &= records_dependencies;
        }
        Ok(SupplierSbom {
            product,
            contents: LockFileReadResult {
                packages,
                records_dependencies,
                main_dependencies_incomplete,
                ..LockFileReadResult::default()
            },
        })
    }

    fn attach_uncontained_files(&mut self) {
        let is_delivered = self.component_delivered_flags();
        let packages: Vec<usize> = (0..self.components.len())
            .filter(|index| {
                is_delivered[*index]
                    && self.appearance(&self.components[*index]) == ComponentAppearance::Package
            })
            .collect();
        let main_package = self.primary.filter(|primary| packages.contains(primary));
        let first_package = packages.first().copied();
        let is_reached = self.reachable_components(packages);
        let files: Vec<usize> = (0..self.components.len())
            .filter(|index| {
                let component = &self.components[*index];
                let is_built_file =
                    component.component.file.is_some() && !component.is_source_of_other;
                is_built_file && is_delivered[*index] && !is_reached[*index]
            })
            .collect();
        match main_package {
            Some(main_package) => {
                for file in files {
                    self.link_components(main_package, LinkKind::Contains, file);
                }
            }
            None if files.is_empty() || first_package.is_none() => {}
            None => self.missing_dependencies.push(UNPACKAGED_FILES.to_owned()),
        }
        let root = main_package.or(first_package).or(self.primary).unwrap_or(0);
        if let Some(root) = self.components.get_mut(root) {
            let missing = &mut self.missing_dependencies;
            root.missing_dependencies.append(missing);
        }
    }

    fn package(
        &self,
        equal_packages: &[usize],
        appearances: &[ComponentAppearance],
        owners: &[Option<usize>],
        limit: &mut ConversionLimit,
    ) -> Result<(LockFilePackage, bool), String> {
        let mut dependencies = BTreeSet::new();
        let mut optional_dependencies = BTreeSet::new();
        let mut files = BTreeSet::new();
        let mut missing: BTreeSet<&str> = BTreeSet::new();
        let mut open: Vec<(usize, bool)> =
            equal_packages.iter().map(|index| (*index, false)).collect();
        let mut visited: HashSet<(usize, bool)> = open.iter().copied().collect();
        while let Some((current, is_optional)) = open.pop() {
            let component = &self.components[current];
            let steps = 1 + component.links.len() + component.missing_dependencies.len();
            limit.use_steps(steps)?;
            files.extend(component.component.file.as_ref());
            missing.extend(component.missing_dependencies.iter().map(String::as_str));
            for (kind, target) in &component.links {
                let is_optional = is_optional || *kind == LinkKind::OptionallyDependsOn;
                let package = match (appearances[*target], owners[*target]) {
                    (ComponentAppearance::NotDelivered, _) => continue,
                    (ComponentAppearance::Package, _) => Some(*target),
                    (_, owner) if *kind != LinkKind::Contains => owner,
                    _ => None,
                };
                match package {
                    Some(package) if is_optional => {
                        optional_dependencies.insert(package);
                    }
                    Some(package) => {
                        dependencies.insert(package);
                    }
                    None if visited.insert((*target, is_optional)) => {
                        open.push((*target, is_optional));
                    }
                    None => {}
                }
            }
        }
        for index in equal_packages {
            dependencies.remove(index);
            optional_dependencies.remove(index);
        }

        let mut texts = |packages: &BTreeSet<usize>| {
            let texts = packages.iter().map(|package| {
                let text = name_and_version(&self.components[*package].component.package);
                limit.use_bytes(text.len()).map(|()| text)
            });
            texts.collect::<Result<BTreeSet<String>, String>>()
        };
        let mut dependencies = texts(&dependencies)?;
        let optional_dependencies = texts(&optional_dependencies)?;
        let file_texts = files
            .iter()
            .flat_map(|file| [Some(&*file.path), file.download_url.as_deref()]);
        let missing_and_file_texts = missing.iter().copied().chain(file_texts.flatten());
        limit.use_bytes(missing_and_file_texts.map(str::len).sum())?;
        dependencies.extend(missing.iter().map(|text| (*text).to_owned()));
        let package = LockFilePackage {
            optional_dependencies: optional_dependencies
                .difference(&dependencies)
                .cloned()
                .collect(),
            dependencies: dependencies.into_iter().collect(),
            files: files.into_iter().cloned().collect(),
            ..self.components[equal_packages[0]].component.package.clone()
        };
        Ok((package, !missing.is_empty()))
    }

    fn appearances(&self) -> Vec<ComponentAppearance> {
        let is_delivered = self.component_delivered_flags();
        let mut appearances: Vec<ComponentAppearance> = self
            .components
            .iter()
            .zip(is_delivered)
            .map(|(component, is_delivered)| {
                if is_delivered {
                    self.appearance(component)
                } else {
                    ComponentAppearance::NotDelivered
                }
            })
            .collect();
        let package_indexes = |appearances: &[ComponentAppearance]| -> Vec<usize> {
            let is_package = |index: &usize| appearances[*index] == ComponentAppearance::Package;
            (0..appearances.len()).filter(is_package).collect()
        };
        let contains_file = |component: &ComponentWithLinks| {
            component.links.iter().any(|(kind, target)| {
                *kind == LinkKind::Contains && self.components[*target].component.file.is_some()
            })
        };
        if let Some(primary) = self.primary
            && let main_component = &self.components[primary]
            && main_component.component.file.is_none()
            && !contains_file(main_component)
            && has_only_a_name(&main_component.component.package)
            && package_indexes(&appearances).len() > 1
        {
            appearances[primary] = ComponentAppearance::NoPackage;
        }
        let is_reached = self.reachable_components(package_indexes(&appearances));
        for (index, component) in self.components.iter().enumerate() {
            let would_be_lost = match appearances[index] {
                ComponentAppearance::PartOfContainer => true,
                ComponentAppearance::NoPackage => !component.missing_dependencies.is_empty(),
                ComponentAppearance::Package | ComponentAppearance::NotDelivered => false,
            };
            if would_be_lost && !is_reached[index] {
                appearances[index] = ComponentAppearance::Package;
            }
        }
        appearances
    }

    fn component_delivered_flags(&self) -> Vec<bool> {
        let mut is_delivered = self.dev_only_components_needed_by_delivered();
        let is_undelivered_file = self.undelivered_files_without_package(&is_delivered);
        for (is_delivered, is_undelivered_file) in is_delivered.iter_mut().zip(is_undelivered_file)
        {
            *is_delivered &= !is_undelivered_file;
        }
        is_delivered
    }

    fn undelivered_files_without_package(&self, is_delivered: &[bool]) -> Vec<bool> {
        let indexes = 0..self.components.len();
        let components = self.components.iter();
        let appearances: Vec<_> = components
            .map(|component| self.appearance(component))
            .collect();
        let components = self.components.iter();
        let mut is_inside: Vec<bool> = components
            .map(|component| component.is_source_of_other && is_only_file(&component.component))
            .collect();
        let mut open: Vec<usize> = indexes
            .clone()
            .filter(|index| !is_delivered[*index] || self.components[*index].is_source_of_other)
            .collect();
        while let Some(container) = open.pop() {
            for (kind, target) in &self.components[container].links {
                let is_own_package = self.primary == Some(*target)
                    || (self.components[*target].component.kind == ComponentKind::Package
                        && appearances[*target] != ComponentAppearance::PartOfContainer);
                if *kind == LinkKind::Contains
                    && !is_own_package
                    && !mem::replace(&mut is_inside[*target], true)
                {
                    open.push(*target);
                }
            }
        }
        let delivered_packages = indexes.filter(|index| {
            is_delivered[*index]
                && !is_inside[*index]
                && appearances[*index] == ComponentAppearance::Package
        });
        let is_reached = self.reachable_components(delivered_packages.collect());
        let is_inside = is_inside.into_iter().zip(is_reached);
        is_inside
            .map(|(is_inside, is_reached)| is_inside && !is_reached)
            .collect()
    }

    fn dev_only_components_needed_by_delivered(&self) -> Vec<bool> {
        let is_delivered = |index: &usize| {
            !self.components[*index].component.is_development_only || self.primary == Some(*index)
        };
        self.reachable_components((0..self.components.len()).filter(is_delivered).collect())
    }

    fn reachable_components(&self, starts: Vec<usize>) -> Vec<bool> {
        let mut is_reached = vec![false; self.components.len()];
        let mut open = starts;
        while let Some(index) = open.pop() {
            if !mem::replace(&mut is_reached[index], true) {
                let links = self.components[index].links.iter();
                open.extend(links.map(|(_, target)| *target));
            }
        }
        is_reached
    }

    fn appearance(&self, component: &ComponentWithLinks) -> ComponentAppearance {
        let SbomComponent { package, kind, .. } = &component.component;
        if component.is_source_of_other || is_only_file(&component.component) {
            return ComponentAppearance::NoPackage;
        }
        let container = component.container.map(|index| &self.components[index]);
        let is_part_of_container = container.is_some_and(|container| {
            let container = &container.component.package;
            repeats_values(package, container)
                && (*kind == ComponentKind::PackageOrFile
                    || has_same_name_and_version(package, container))
        });
        if is_part_of_container {
            ComponentAppearance::PartOfContainer
        } else {
            ComponentAppearance::Package
        }
    }

    fn owners(&self, appearances: &[ComponentAppearance]) -> Vec<Option<usize>> {
        let mut owners = vec![None; self.components.len()];
        for index in 0..self.components.len() {
            if appearances[index] != ComponentAppearance::Package {
                continue;
            }
            let mut open = vec![index];
            while let Some(container) = open.pop() {
                for (kind, target) in &self.components[container].links {
                    if *kind == LinkKind::Contains
                        && appearances[*target] != ComponentAppearance::Package
                        && owners[*target].is_none()
                    {
                        owners[*target] = Some(index);
                        open.push(*target);
                    }
                }
            }
        }
        owners
    }
}

fn package_values(package: &LockFilePackage) -> [Option<&str>; 11] {
    [
        Some(&package.name),
        Some(&package.version),
        package.ecosystem.as_deref(),
        package.license.as_deref(),
        package.declared_license.as_deref(),
        package.author.as_deref(),
        package.repository.as_deref(),
        package.source.as_deref(),
        package.checksum.as_deref(),
        package.purl.as_deref(),
        package.cpe.as_deref(),
    ]
}

fn text_bytes(package: &LockFilePackage) -> usize {
    let values = package_values(package).into_iter().flatten();
    values.map(str::len).sum()
}

fn clear_shortened_addresses(component: &mut SbomComponent) {
    let package = &mut component.package;
    let file_address = component.file.as_mut().map(|file| &mut file.download_url);
    for address in [
        &mut package.repository,
        &mut package.source,
        &mut package.purl,
        &mut package.cpe,
    ]
    .into_iter()
    .chain(file_address)
    {
        address.take_if(|address| text_exceeds_limit(address));
    }
}

fn has_same_name_and_version(left: &LockFilePackage, right: &LockFilePackage) -> bool {
    left.name == right.name && left.version == right.version
}

fn fill_missing_values(known: &mut SbomComponent, repeated: SbomComponent) {
    let known_package = &mut known.package;
    let package = repeated.package;
    for (value, other) in [
        (&mut known_package.ecosystem, package.ecosystem),
        (&mut known_package.license, package.license),
        (
            &mut known_package.declared_license,
            package.declared_license,
        ),
        (&mut known_package.author, package.author),
        (&mut known_package.repository, package.repository),
        (&mut known_package.source, package.source),
        (&mut known_package.checksum, package.checksum),
        (&mut known_package.purl, package.purl),
        (&mut known_package.cpe, package.cpe),
    ] {
        *value = value.take().or(other);
    }
    known.file = known.file.take().or(repeated.file);
    known.is_development_only &= repeated.is_development_only;
}

fn is_only_file(component: &SbomComponent) -> bool {
    match component.kind {
        ComponentKind::Package => false,
        ComponentKind::PackageOrFile => has_only_a_name(&component.package),
        ComponentKind::File => true,
    }
}

fn has_only_a_name(package: &LockFilePackage) -> bool {
    package.version.is_empty()
        && [
            &package.license,
            &package.declared_license,
            &package.author,
            &package.purl,
            &package.cpe,
        ]
        .into_iter()
        .all(Option::is_none)
}

fn repeats_values(package: &LockFilePackage, container: &LockFilePackage) -> bool {
    let is_repeated =
        |value: &Option<String>, outer: &Option<String>| value.is_none() || value == outer;
    (package.version.is_empty() || package.version == container.version)
        && is_repeated(&package.license, &container.license)
        && is_repeated(&package.declared_license, &container.declared_license)
        && is_repeated(&package.author, &container.author)
        && is_repeated(&package.cpe, &container.cpe)
        && purl_repeats_container_ignoring_query_fragment(
            package.purl.as_deref(),
            container.purl.as_deref(),
        )
}

fn purl_repeats_container_ignoring_query_fragment(
    purl: Option<&str>,
    container_purl: Option<&str>,
) -> bool {
    let Some(purl) = purl.and_then(|purl| purl.split(['?', '#']).next()) else {
        return true;
    };
    let rest_of_container = container_purl.and_then(|container| container.strip_prefix(purl));
    rest_of_container.is_some_and(|rest| rest.is_empty() || rest.starts_with(['?', '#']))
}

fn name_and_version(package: &LockFilePackage) -> String {
    match package.version.as_str() {
        "" => package.name.clone(),
        version => format!("{}@{version}", package.name),
    }
}
