/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, Read};

use gradient_api_types::{
    BeforeAfterValue, ChangedDependencies, ChangedFileCounts, ChangedPackage, ChangedPackageField,
    ChangedPackageValue, PackageVersion, PackagesWithChange, PublishedSbomChanges, ValueChange,
};
use serde::Deserialize;

const MAX_LISTED_PACKAGES: usize = 200;
const MAX_LISTED_DEPENDENCIES: usize = 5;
const COMPANY_REFERENCE: &str = "rfc-9116";
const FILE_NAME_PROPERTY: &str = "bsi:component:filename";
const DECLARED_LICENSE_PROPERTY: &str = "gradient:declaredLicense";
const LICENSE_TEXT_PROPERTY: &str = "gradient:licenseText:";
const EXCHANGE_REASON_PROPERTY: &str = "gradient:exchangeReason";

pub fn read_package_changes(
    before: impl Read,
    after: &[u8],
) -> serde_json::Result<PublishedSbomChanges> {
    let before = Document::read(serde_json::from_reader(BufReader::new(before))?);
    let after = Document::read(serde_json::from_slice(after)?);
    Ok(compare(before, after))
}

pub fn read_product_name(cyclonedx: impl Read) -> serde_json::Result<String> {
    let document: ProductNameDocument = serde_json::from_reader(BufReader::new(cyclonedx))?;
    Ok(document.metadata.component.name)
}

#[derive(Deserialize)]
struct ProductNameDocument {
    metadata: MetadataWithComponent,
}

#[derive(Deserialize)]
struct MetadataWithComponent {
    component: NamedComponent,
}

#[derive(Deserialize)]
struct NamedComponent {
    name: String,
}

/// Both files can reach 100 MB each, so the parser can reduce each component to `Package` as it processes
/// the file.
#[derive(Deserialize)]
struct WrittenDocument {
    metadata: WrittenMetadata,
    #[serde(default)]
    components: Vec<Package>,
    #[serde(default)]
    dependencies: Vec<WrittenDependencies>,
}

#[derive(Deserialize)]
struct WrittenMetadata {
    component: Package,
    manufacturer: Option<Organization>,
    #[serde(default)]
    properties: Vec<Property>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WrittenDependencies {
    r#ref: HashedText,
    #[serde(default)]
    depends_on: Vec<HashedText>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(from = "String")]
struct HashedText(u64);

impl From<String> for HashedText {
    fn from(text: String) -> Self {
        Self(hash_of(&text))
    }
}

#[derive(Hash, Deserialize)]
struct Property {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct Organization {
    name: Option<String>,
    #[serde(default)]
    contact: Vec<EmailContact>,
    #[serde(default)]
    url: Vec<String>,
}

#[derive(Deserialize)]
struct EmailContact {
    email: Option<String>,
}

impl Organization {
    fn text(self) -> String {
        let emails = self.contact.into_iter().filter_map(|contact| contact.email);
        let contacts: Vec<String> = emails.chain(self.url).collect();
        match (self.name, contacts.join(", ")) {
            (Some(name), contacts) if contacts.is_empty() => name,
            (Some(name), contacts) => format!("{name} ({contacts})"),
            (None, contacts) => contacts,
        }
    }
}

#[derive(Deserialize)]
struct WrittenLicense {
    expression: Option<String>,
    acknowledgement: Option<String>,
}

#[derive(Hash, Deserialize)]
struct FileHash {
    alg: String,
    content: String,
}

#[derive(Deserialize)]
struct ExternalReference {
    r#type: String,
    url: String,
    #[serde(default)]
    hashes: Vec<FileHash>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WrittenComponent {
    #[serde(rename = "bom-ref")]
    bom_ref: String,
    name: String,
    version: Option<String>,
    manufacturer: Option<Organization>,
    #[serde(default)]
    licenses: Vec<WrittenLicense>,
    purl: Option<String>,
    cpe: Option<String>,
    scope: Option<String>,
    #[serde(default)]
    external_references: Vec<ExternalReference>,
    #[serde(default)]
    properties: Vec<Property>,
    #[serde(default)]
    components: Vec<PackagedFile>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(from = "WrittenFile")]
struct PackagedFile {
    name: u64,
    contents: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WrittenFile {
    #[serde(default)]
    hashes: Vec<FileHash>,
    #[serde(default)]
    external_references: Vec<ExternalReference>,
    #[serde(default)]
    properties: Vec<Property>,
}

impl From<WrittenFile> for PackagedFile {
    fn from(file: WrittenFile) -> Self {
        let names = file.properties.iter();
        let names: Vec<&Property> = names.filter(|p| p.name == FILE_NAME_PROPERTY).collect();
        let references = file.external_references.iter();
        let hashes: Vec<&FileHash> = file
            .hashes
            .iter()
            .chain(references.flat_map(|reference| &reference.hashes))
            .collect();
        Self {
            name: hash_of(&names),
            contents: hash_of(&hashes),
        }
    }
}

#[derive(PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "WrittenComponent")]
struct Package {
    bom_ref: HashedText,
    ecosystem: HashedText,
    name: String,
    version: Option<String>,
    license: Option<String>,
    declared_license: Option<String>,
    creator: Option<String>,
    purl: Option<String>,
    cpe: Option<String>,
    source_url: Option<String>,
    scope: Option<String>,
    security_contact: Option<String>,
    files: Vec<PackagedFile>,
    dependency_names: Vec<HashedText>,
}

impl From<WrittenComponent> for Package {
    fn from(written: WrittenComponent) -> Self {
        let mut files = written.components;
        files.sort_unstable();
        files.shrink_to_fit();
        let (company, sources): (Vec<_>, Vec<_>) = written
            .external_references
            .into_iter()
            .partition(|reference| reference.r#type == COMPANY_REFERENCE);
        let mut licenses = written.licenses.into_iter();
        let mut properties = written.properties.into_iter();
        let ecosystem = written.bom_ref.split_once(':').map(|(name, _)| name);
        Self {
            ecosystem: HashedText(hash_of(&ecosystem)),
            bom_ref: written.bom_ref.into(),
            name: written.name,
            version: written.version,
            license: licenses
                .find(|license| license.acknowledgement.as_deref() != Some("declared"))
                .and_then(|license| license.expression),
            declared_license: properties
                .find(|property| property.name == DECLARED_LICENSE_PROPERTY)
                .map(|property| property.value),
            creator: written.manufacturer.map(Organization::text),
            purl: written.purl,
            cpe: written.cpe,
            source_url: sources.into_iter().next().map(|source| source.url),
            scope: written.scope,
            security_contact: company.into_iter().next().map(|company| company.url),
            files,
            dependency_names: Vec::new(),
        }
    }
}

fn hash_of(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

struct Document {
    product: Package,
    packages: BTreeMap<String, Vec<Package>>,
    package_names: HashMap<HashedText, String>,
    manufacturer: Option<String>,
    exchange_reason: Option<String>,
    license_texts: BTreeSet<u64>,
}

impl Document {
    fn read(written: WrittenDocument) -> Self {
        let mut product = written.metadata.component;
        let mut packages = written.components;
        let names: HashMap<HashedText, HashedText> = packages
            .iter()
            .map(|package| (package.bom_ref, HashedText(hash_of(&package.name))))
            .collect();
        let needed: HashMap<HashedText, Vec<HashedText>> = written
            .dependencies
            .into_iter()
            .map(|list| (list.r#ref, list.depends_on))
            .collect();
        for package in packages.iter_mut().chain([&mut product]) {
            let needed = needed.get(&package.bom_ref).into_iter().flatten();
            let needed: BTreeSet<HashedText> =
                needed.filter_map(|id| names.get(id).copied()).collect();
            package.dependency_names = needed.into_iter().collect();
            package.bom_ref = HashedText(0);
        }
        product.creator = None;

        let mut package_names = HashMap::new();
        let mut packages_by_name: BTreeMap<String, Vec<Package>> = BTreeMap::new();
        for package in packages {
            package_names
                .entry(HashedText(hash_of(&package.name)))
                .or_insert_with(|| package.name.clone());
            let same_name = packages_by_name.entry(package.name.clone()).or_default();
            same_name.push(package);
        }
        for same_name in packages_by_name.values_mut() {
            same_name.sort_by(|a, b| a.version.cmp(&b.version));
        }
        let mut exchange_reason = None;
        let mut license_texts = BTreeSet::new();
        for property in written.metadata.properties {
            if property.name == EXCHANGE_REASON_PROPERTY {
                exchange_reason = Some(property.value);
            } else if property.name.starts_with(LICENSE_TEXT_PROPERTY) {
                license_texts.insert(hash_of(&property));
            }
        }
        Self {
            product,
            packages: packages_by_name,
            package_names,
            manufacturer: written.metadata.manufacturer.map(Organization::text),
            exchange_reason,
            license_texts,
        }
    }

    fn ignore_values_of_one_release(&mut self, after: &Self) {
        let (own, other) = (&mut self.product, &after.product);
        own.version.clone_from(&other.version);
        own.purl.clone_from(&other.purl);
        own.cpe.clone_from(&other.cpe);
        own.source_url.clone_from(&other.source_url);
        self.exchange_reason.clone_from(&after.exchange_reason);
    }
}

fn compare(mut before: Document, after: Document) -> PublishedSbomChanges {
    if before.product.version != after.product.version {
        before.ignore_values_of_one_release(&after);
    }
    let mut package_names = before.package_names;
    package_names.extend(after.package_names);
    let mut changes = PublishedSbomChanges {
        manufacturer: changed_value(&before.manufacturer, &after.manufacturer),
        security_contact: changed_value(
            &before.product.security_contact,
            &after.product.security_contact,
        ),
        exchange_reason: changed_value(&before.exchange_reason, &after.exchange_reason),
        license_texts_changed: before.license_texts != after.license_texts,
        ..Default::default()
    };
    changes.changed.extend(changed_package(
        &before.product,
        &after.product,
        &package_names,
    ));
    for (name, after) in after.packages {
        let before = before.packages.remove(&name).unwrap_or_default();
        compare_packages_of_name(before, after, &package_names, &mut changes);
    }
    let removed = before.packages.into_values().flatten();
    changes.removed.extend(removed.map(package_version));

    changes.removed.sort_by(|a, b| a.name.cmp(&b.name));
    changes.changed.sort_by(|a, b| a.name.cmp(&b.name));
    changes.added_count = shorten(&mut changes.added, MAX_LISTED_PACKAGES);
    changes.removed_count = shorten(&mut changes.removed, MAX_LISTED_PACKAGES);
    changes.changed_count = count_of(&changes.changed);
    changes.packages_by_change = count_and_shorten_changed_packages(&mut changes.changed);
    changes
}

fn count_and_shorten_changed_packages(
    changed: &mut Vec<ChangedPackage>,
) -> Vec<PackagesWithChange> {
    let mut positions: BTreeMap<_, Vec<usize>> = BTreeMap::new();
    for (position, package) in changed.iter().enumerate() {
        for change in changes_of_package(package) {
            positions.entry(change).or_default().push(position);
        }
    }
    let max_per_change = MAX_LISTED_PACKAGES / positions.len().max(1);
    let first_of_every_change = positions
        .values()
        .flat_map(|positions| positions.iter().take(max_per_change).copied());
    let mut listed: BTreeSet<usize> = first_of_every_change.collect();
    let not_listed: Vec<usize> = (0..changed.len())
        .filter(|position| !listed.contains(position))
        .take(MAX_LISTED_PACKAGES - listed.len())
        .collect();
    listed.extend(not_listed);

    let mut position = 0..;
    changed.retain(|_| {
        position
            .next()
            .is_some_and(|position| listed.contains(&position))
    });
    positions
        .into_iter()
        .map(|((field, change), positions)| PackagesWithChange {
            field,
            change,
            count: count_of(&positions),
        })
        .collect()
}

fn changes_of_package(
    package: &ChangedPackage,
) -> impl Iterator<Item = (ChangedPackageField, ValueChange)> {
    let values = package.values.iter().map(|value| {
        let change = match (&value.before, &value.after) {
            (None, _) => ValueChange::Added,
            (_, None) => ValueChange::Removed,
            _ => ValueChange::Changed,
        };
        (value.field, change)
    });
    let dependencies = package.dependencies.iter();
    let files = package.files.iter();
    values
        .chain(dependencies.map(|_| (ChangedPackageField::Dependencies, ValueChange::Changed)))
        .chain(files.map(|_| (ChangedPackageField::Files, ValueChange::Changed)))
}

fn compare_packages_of_name(
    mut before: Vec<Package>,
    mut after: Vec<Package>,
    package_names: &HashMap<HashedText, String>,
    changes: &mut PublishedSbomChanges,
) {
    remove_pairs(&mut before, &mut after, hash_of);
    let mut pairs = remove_pairs(&mut before, &mut after, |package| {
        (package.ecosystem, package.version.clone())
    });
    pairs.extend(remove_pairs(&mut before, &mut after, |package| {
        package.ecosystem
    }));
    let changed = pairs
        .iter()
        .filter_map(|(before, after)| changed_package(before, after, package_names));
    changes.changed.extend(changed);
    changes.added.extend(after.into_iter().map(package_version));
    changes
        .removed
        .extend(before.into_iter().map(package_version));
}

fn remove_pairs<T, K: Hash + Eq>(
    before: &mut Vec<T>,
    after: &mut Vec<T>,
    key: impl Fn(&T) -> K,
) -> Vec<(T, T)> {
    let mut positions: HashMap<K, VecDeque<usize>> = HashMap::new();
    for (position, entry) in after.iter().enumerate() {
        positions.entry(key(entry)).or_default().push_back(position);
    }
    let mut unpaired: Vec<Option<T>> = std::mem::take(after).into_iter().map(Some).collect();
    let mut pairs = Vec::new();
    for entry in std::mem::take(before) {
        let position = positions.get_mut(&key(&entry));
        match position.and_then(VecDeque::pop_front) {
            Some(position) => pairs.extend(unpaired[position].take().map(|other| (entry, other))),
            None => before.push(entry),
        }
    }
    after.extend(unpaired.into_iter().flatten());
    pairs
}

fn changed_package(
    before: &Package,
    after: &Package,
    package_names: &HashMap<HashedText, String>,
) -> Option<ChangedPackage> {
    use ChangedPackageField::*;
    let named = |package: &Package| Some(package.name.clone());
    let fields = [
        (Name, named(before), named(after)),
        (Version, before.version.clone(), after.version.clone()),
        (License, before.license.clone(), after.license.clone()),
        (
            DeclaredLicense,
            before.declared_license.clone(),
            after.declared_license.clone(),
        ),
        (Creator, before.creator.clone(), after.creator.clone()),
        (Purl, before.purl.clone(), after.purl.clone()),
        (Cpe, before.cpe.clone(), after.cpe.clone()),
        (
            SourceUrl,
            before.source_url.clone(),
            after.source_url.clone(),
        ),
        (Delivery, delivery(before), delivery(after)),
    ];
    let values: Vec<ChangedPackageValue> = fields
        .into_iter()
        .filter(|(_, before, after)| before != after)
        .map(|(field, before, after)| ChangedPackageValue {
            field,
            before,
            after,
        })
        .collect();
    let files = changed_files(&before.files, &after.files);
    let dependencies = changed_dependencies(before, after, package_names);
    let is_changed = !values.is_empty() || files.is_some() || dependencies.is_some();
    is_changed.then(|| ChangedPackage {
        name: after.name.clone(),
        version: after.version.clone(),
        values,
        files,
        dependencies,
    })
}

fn delivery(package: &Package) -> Option<String> {
    let delivery = match package.scope.as_deref() {
        Some("excluded") => "build_only",
        Some("required") => "not_delivered",
        _ => "delivered",
    };
    Some(delivery.to_owned())
}

fn changed_files(before: &[PackagedFile], after: &[PackagedFile]) -> Option<ChangedFileCounts> {
    if before == after {
        return None;
    }
    let (mut before, mut after) = (before.to_vec(), after.to_vec());
    remove_pairs(&mut before, &mut after, |file| *file);
    let changed = remove_pairs(&mut before, &mut after, |file| file.name);
    Some(ChangedFileCounts {
        added: count_of(&after),
        removed: count_of(&before),
        changed: count_of(&changed),
    })
}

fn changed_dependencies(
    before: &Package,
    after: &Package,
    package_names: &HashMap<HashedText, String>,
) -> Option<ChangedDependencies> {
    let only_in = |list: &Package, other: &Package| {
        let own = list.dependency_names.iter();
        let mut names: Vec<&String> = own
            .filter(|name| other.dependency_names.binary_search(name).is_err())
            .filter_map(|name| package_names.get(name))
            .collect();
        names.sort_unstable();
        let count = shorten(&mut names, MAX_LISTED_DEPENDENCIES);
        let names: Vec<String> = names.into_iter().cloned().collect();
        (names, count)
    };
    if before.dependency_names == after.dependency_names {
        return None;
    }
    let (added, added_count) = only_in(after, before);
    let (removed, removed_count) = only_in(before, after);
    Some(ChangedDependencies {
        added,
        added_count,
        removed,
        removed_count,
    })
}

fn changed_value(before: &Option<String>, after: &Option<String>) -> Option<BeforeAfterValue> {
    (before != after).then(|| BeforeAfterValue {
        before: before.clone(),
        after: after.clone(),
    })
}

fn package_version(package: Package) -> PackageVersion {
    PackageVersion {
        name: package.name,
        version: package.version,
    }
}

fn shorten<T>(list: &mut Vec<T>, max: usize) -> u32 {
    let count = count_of(list);
    list.truncate(max);
    count
}

fn count_of<T>(list: &[T]) -> u32 {
    u32::try_from(list.len()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn package(name: &str, version: &str) -> Value {
        json!({
            "type": "library", "bom-ref": format!("{name}@{version}"), "name": name, "version": version,
            "licenses": [{"expression": "MIT", "acknowledgement": "concluded"}],
            "manufacturer": {"name": "Ada", "contact": [{"email": "ada@example.com"}]},
            "properties": [{"name": "nix:store_path", "value": format!("/nix/store/{name}")}],
            "components": [{
                "type": "file", "bom-ref": format!("{name}/file"), "name": name,
                "properties": [{"name": "bsi:component:filename", "value": "bin/tool"}],
                "externalReferences": [{"type": "distribution", "url": "nix-store:/nix/store/a",
                    "hashes": [{"alg": "SHA-512", "content": "aa"}]}],
            }],
        })
    }

    fn document(packages: &[Value]) -> Value {
        json!({
            "metadata": {
                "component": {"type": "application", "bom-ref": "product", "name": "Gateway", "version": "1.0"},
                "manufacturer": {"name": "Acme", "url": ["https://acme.example"]},
                "properties": [{"name": "gradient:complete", "value": "true"}],
            },
            "components": packages,
            "dependencies": [{"ref": "product", "dependsOn": []}],
        })
    }

    fn changes(before: &Value, after: &Value) -> PublishedSbomChanges {
        let before = before.to_string();
        read_package_changes(before.as_bytes(), after.to_string().as_bytes()).expect("documents")
    }

    fn text_change(before: &str, after: &str) -> Option<BeforeAfterValue> {
        Some(BeforeAfterValue {
            before: Some(before.to_owned()),
            after: Some(after.to_owned()),
        })
    }

    fn value(
        field: ChangedPackageField,
        before: Option<&str>,
        after: Option<&str>,
    ) -> ChangedPackageValue {
        ChangedPackageValue {
            field,
            before: before.map(str::to_owned),
            after: after.map(str::to_owned),
        }
    }

    #[test]
    fn equal_documents_have_no_changes_even_with_other_store_paths() {
        let before = document(&[package("curl", "8.0")]);
        let mut after = before.clone();
        after["components"][0]["properties"][0]["value"] = "/nix/store/other".into();
        assert_eq!(changes(&before, &after), PublishedSbomChanges::default());
    }

    #[test]
    fn a_new_version_is_a_change_and_not_an_added_and_removed_package() {
        let before = document(&[
            package("curl", "8.0"),
            package("zlib", "1.2"),
            package("zlib", "1.3"),
        ]);
        let after = document(&[
            package("jq", "1.7"),
            package("zlib", "1.3"),
            package("zlib", "1.4"),
        ]);
        let changes = changes(&before, &after);
        assert_eq!(changes.added[0].name, "jq");
        assert_eq!(changes.removed[0].name, "curl");
        assert_eq!((changes.added_count, changes.removed_count), (1, 1));
        assert_eq!(changes.changed_count, 1);
        assert_eq!(changes.changed[0].name, "zlib");
        assert_eq!(
            changes.changed[0].values,
            [value(
                ChangedPackageField::Version,
                Some("1.2"),
                Some("1.4")
            )]
        );
    }

    fn package_of_kind(kind: &str, name: &str, version: &str) -> Value {
        let mut package = package(name, version);
        package["bom-ref"] = format!("{kind}:{name}@{version}").into();
        package["purl"] = format!("pkg:{kind}/{name}@{version}").into();
        package
    }

    fn names_and_versions(packages: &[PackageVersion]) -> Vec<(&str, Option<&str>)> {
        let packages = packages.iter();
        packages
            .map(|package| (package.name.as_str(), package.version.as_deref()))
            .collect()
    }

    #[test]
    fn every_kind_of_change_has_its_number_and_packages_beyond_the_limit() {
        use ChangedPackageField::*;
        let names: Vec<String> = (0..500).map(|n| format!("crate-{n:03}")).collect();
        let packages: Vec<Value> = names.iter().map(|name| package(name, "1")).collect();
        let before = document(&packages);
        let mut after = before.clone();
        for (position, name) in names.iter().enumerate() {
            let package = &mut after["components"][position];
            if position < 480 {
                package["cpe"] = format!("cpe:2.3:a:{name}").into();
            }
            if position >= 400 {
                package["licenses"][0]["expression"] = "ISC".into();
            }
            if position >= 497 {
                package["manufacturer"] = Value::Null;
                package["components"] = json!([]);
            }
        }
        after["dependencies"] = json!([{"ref": "crate-499@1", "dependsOn": ["crate-000@1"]}]);
        let changes = changes(&before, &after);
        let count = |field, change, count| PackagesWithChange {
            field,
            change,
            count,
        };
        assert_eq!(
            changes.packages_by_change,
            [
                count(License, ValueChange::Changed, 100),
                count(Creator, ValueChange::Removed, 3),
                count(Cpe, ValueChange::Added, 480),
                count(Dependencies, ValueChange::Changed, 1),
                count(Files, ValueChange::Changed, 3),
            ]
        );
        assert_eq!((changes.changed.len(), changes.changed_count), (200, 500));
        assert!(changes.changed.is_sorted_by_key(|package| &package.name));
        let listed = |field| {
            let packages = changes.changed.iter();
            packages
                .filter(|package| package.values.iter().any(|value| value.field == field))
                .count()
        };
        assert_eq!((listed(License), listed(Creator)), (43, 3));
        assert!(changes.changed.last().expect("499").dependencies.is_some());
    }

    #[test]
    fn a_new_crate_with_the_name_of_an_updated_nix_package_is_an_added_package() {
        let before = document(&[package_of_kind("nix", "openssl", "3.4.0")]);
        let after = document(&[
            package_of_kind("cargo", "openssl", "0.10.70"),
            package_of_kind("nix", "openssl", "3.4.1"),
        ]);
        let updated = changes(&before, &after);
        assert_eq!(
            names_and_versions(&updated.added),
            [("openssl", Some("0.10.70"))]
        );
        assert_eq!(updated.removed_count, 0);
        assert_eq!(updated.changed_count, 1);
        assert_eq!(
            updated.changed[0].values,
            [
                value(ChangedPackageField::Version, Some("3.4.0"), Some("3.4.1")),
                value(
                    ChangedPackageField::Purl,
                    Some("pkg:nix/openssl@3.4.0"),
                    Some("pkg:nix/openssl@3.4.1")
                ),
            ]
        );

        let replaced = changes(
            &before,
            &document(&[package_of_kind("cargo", "openssl", "3.4.0")]),
        );
        assert_eq!(
            (
                replaced.added_count,
                replaced.removed_count,
                replaced.changed_count
            ),
            (1, 1, 0)
        );
    }

    #[test]
    fn a_changed_license_is_not_hidden_by_a_new_crate_of_the_same_name_and_version() {
        let with_license = |kind: &str, license: &str| {
            let mut zlib = package_of_kind(kind, "zlib", "1.3");
            zlib["licenses"][0]["expression"] = license.into();
            zlib
        };
        let before = document(&[with_license("nix", "Zlib")]);
        let after = document(&[
            with_license("cargo", "MIT"),
            with_license("nix", "Apache-2.0"),
        ]);
        let changes = changes(&before, &after);
        assert_eq!(names_and_versions(&changes.added), [("zlib", Some("1.3"))]);
        assert_eq!((changes.removed_count, changes.changed_count), (0, 1));
        assert_eq!(
            changes.changed[0].values,
            [value(
                ChangedPackageField::License,
                Some("Zlib"),
                Some("Apache-2.0")
            )]
        );
    }

    #[test]
    fn a_corrected_or_removed_package_url_is_a_change_of_the_same_package() {
        let old = package_of_kind("nix", "openssl", "1.1.1");
        let before = document(&[old.clone(), package_of_kind("nix", "openssl", "3.4.0")]);
        let github = "pkg:github/openssl/openssl@3.4.0";
        for purl in [Some(github), None] {
            let mut corrected = package_of_kind("nix", "openssl", "3.4.0");
            corrected["purl"] = purl.into();
            let after = document(&[corrected, old.clone()]);
            let changes = changes(&before, &after);
            assert_eq!((changes.added_count, changes.removed_count), (0, 0));
            assert_eq!(changes.changed_count, 1);
            let corrected = value(
                ChangedPackageField::Purl,
                Some("pkg:nix/openssl@3.4.0"),
                purl,
            );
            assert_eq!(changes.changed[0].values, [corrected]);
        }
    }

    #[test]
    fn many_versions_of_one_package_are_paired_in_order() {
        let versions = |numbers: std::ops::Range<u32>| {
            let packages: Vec<Value> = numbers
                .map(|number| package("curl", &format!("8.{number:04}")))
                .collect();
            document(&packages)
        };
        let changes = changes(&versions(0..2_000), &versions(1_000..3_000));
        assert_eq!((changes.added_count, changes.removed_count), (0, 0));
        assert_eq!(changes.changed_count, 1_000);
        let first = &changes.changed[0];
        assert_eq!(
            first.values,
            [value(
                ChangedPackageField::Version,
                Some("8.0000"),
                Some("8.2000")
            )]
        );
    }

    #[test]
    fn every_changed_value_of_a_package_has_its_name_and_both_texts() {
        use ChangedPackageField::*;
        let before = document(&[package("curl", "8.0"), package("zlib", "1.3")]);
        let mut after = before.clone();
        let curl = &mut after["components"][0];
        curl["licenses"][0]["expression"] = "curl".into();
        curl["manufacturer"]["name"] = "Daniel".into();
        curl["purl"] = "pkg:generic/curl@8.0".into();
        curl["cpe"] = "cpe:2.3:a:haxx:curl:8.0".into();
        curl["scope"] = "excluded".into();
        curl["externalReferences"] =
            json!([{"type": "source-distribution", "url": "https://curl.se/curl.tar.xz"}]);
        curl["properties"] = json!([{"name": "gradient:declaredLicense", "value": "MIT"}]);
        let changes = changes(&before, &after);
        assert_eq!(changes.changed_count, 1);
        let curl = &changes.changed[0];
        assert_eq!(
            curl.values,
            [
                value(License, Some("MIT"), Some("curl")),
                value(DeclaredLicense, None, Some("MIT")),
                value(
                    Creator,
                    Some("Ada (ada@example.com)"),
                    Some("Daniel (ada@example.com)")
                ),
                value(Purl, None, Some("pkg:generic/curl@8.0")),
                value(Cpe, None, Some("cpe:2.3:a:haxx:curl:8.0")),
                value(SourceUrl, None, Some("https://curl.se/curl.tar.xz")),
                value(Delivery, Some("delivered"), Some("build_only")),
            ]
        );
        assert_eq!((&curl.files, &curl.dependencies), (&None, &None));
    }

    #[test]
    fn a_declared_license_does_not_count_as_the_license() {
        let before = document(&[package("curl", "8.0")]);
        let mut after = before.clone();
        after["components"][0]["licenses"][0]["acknowledgement"] = "declared".into();
        let changes = changes(&before, &after);
        let license = value(ChangedPackageField::License, Some("MIT"), None);
        assert_eq!(changes.changed[0].values, [license]);
    }

    #[test]
    fn files_are_counted_as_added_removed_and_changed() {
        let file = |name: &str, content: &str| {
            json!({
                "type": "file", "bom-ref": name, "name": "curl",
                "properties": [{"name": "bsi:component:filename", "value": name}],
                "hashes": [{"alg": "SHA-512", "content": content}],
            })
        };
        let with_files = |files: &[Value]| {
            let mut curl = package("curl", "8.0");
            curl["components"] = files.into();
            document(&[curl])
        };
        let before = with_files(&[
            file("bin/curl", "a"),
            file("bin/old", "b"),
            file("share/same", "c"),
        ]);
        let after = with_files(&[
            file("share/same", "c"),
            file("bin/curl", "x"),
            file("bin/new", "y"),
            file("bin/newer", "z"),
        ]);
        let changes = changes(&before, &after);
        let curl = &changes.changed[0];
        let files = ChangedFileCounts {
            added: 2,
            removed: 1,
            changed: 1,
        };
        assert_eq!(curl.files, Some(files));
        assert_eq!((curl.values.len(), &curl.dependencies), (0, &None));
    }

    #[test]
    fn dependencies_are_named_up_to_five_and_counted() {
        let names = ["curl", "a", "b", "c", "d", "e", "f", "old"];
        let mut before = document(&names.map(|name| package(name, "1")));
        let needs = |names: &[&str]| {
            let ids: Vec<String> = names.iter().map(|name| format!("{name}@1")).collect();
            json!([{"ref": "curl@1", "dependsOn": ids}])
        };
        let mut after = before.clone();
        before["dependencies"] = needs(&["old", "a"]);
        after["dependencies"] = needs(&["f", "e", "d", "c", "b", "a"]);
        after["components"].as_array_mut().expect("list").pop();
        after["components"][6] = package("f", "2");
        after["dependencies"][0]["dependsOn"][0] = "f@2".into();
        let changes = changes(&before, &after);
        let curl = changes
            .changed
            .iter()
            .find(|package| package.name == "curl");
        let expected = ChangedDependencies {
            added: ["b", "c", "d", "e", "f"].map(str::to_owned).into(),
            added_count: 5,
            removed: vec!["old".to_owned()],
            removed_count: 1,
        };
        let curl = curl.expect("curl changed");
        assert_eq!(curl.dependencies.as_ref(), Some(&expected));
        assert_eq!((curl.values.len(), &curl.files), (0, &None));

        let mut more = after.clone();
        let mut packages = names.map(|name| package(name, "1")).to_vec();
        packages.push(package("extra", "1"));
        more["components"] = packages.into();
        more["dependencies"] = needs(&["a", "b", "c", "d", "e", "f", "extra"]);
        before["dependencies"] = needs(&[]);
        let changes = super::tests::changes(&before, &more);
        let curl = changes.changed[0].dependencies.as_ref().expect("changed");
        assert_eq!((curl.added.len(), curl.added_count), (5, 7));
        assert_eq!(curl.added[4], "e");
    }

    #[test]
    fn another_version_of_a_dependency_is_no_changed_dependency() {
        let needs_zlib = |version: &str| {
            let mut document = document(&[package("curl", "8.0"), package("zlib", version)]);
            document["dependencies"] =
                json!([{"ref": "curl@8.0", "dependsOn": [format!("zlib@{version}")]}]);
            document
        };
        let changes = changes(&needs_zlib("1.2"), &needs_zlib("1.3"));
        assert_eq!(changes.changed_count, 1);
        assert_eq!(changes.changed[0].name, "zlib");
    }

    #[test]
    fn the_company_values_and_reasons_are_apart_from_the_packages() {
        let before = document(&[]);
        let mut after = before.clone();
        after["metadata"]["manufacturer"]["name"] = "Acme Europe".into();
        after["metadata"]["component"]["manufacturer"] = json!({"name": "Acme Europe"});
        after["metadata"]["component"]["externalReferences"] =
            json!([{"type": "rfc-9116", "url": "https://acme.example/security.txt"}]);
        after["metadata"]["properties"] = json!([
            {"name": "gradient:exchangeReason", "value": "Rebuilt"},
            {"name": "gradient:licenseText:LicenseRef-acme", "value": "Text"},
        ]);
        let changes = changes(&before, &after);
        assert_eq!(changes.changed, []);
        assert_eq!(
            changes.manufacturer,
            text_change(
                "Acme (https://acme.example)",
                "Acme Europe (https://acme.example)"
            )
        );
        assert!(changes.security_contact.is_some());
        let reason = changes.exchange_reason.and_then(|reason| reason.after);
        assert_eq!(reason.as_deref(), Some("Rebuilt"));
        assert!(changes.license_texts_changed);
    }

    #[test]
    fn another_release_does_not_report_its_version_and_exchange_reason_as_changes() {
        let mut before = document(&[package("ring", "0.17")]);
        before["metadata"]["component"]["version"] = "1.2".into();
        before["metadata"]["component"]["cpe"] = "cpe:2.3:a:acme:gateway:1.2".into();
        before["metadata"]["properties"] =
            json!([{"name": "gradient:exchangeReason", "value": "Rebuilt"}]);
        let mut after = document(&[package("ring", "0.18")]);
        after["metadata"]["component"]["version"] = "1.3".into();
        after["metadata"]["component"]["cpe"] = "cpe:2.3:a:acme:gateway:1.3".into();
        let changes = changes(&before, &after);
        assert_eq!(changes.exchange_reason, None);
        assert_eq!(changes.changed_count, 1);
        assert_eq!(changes.changed[0].name, "ring");
    }

    #[test]
    fn a_renamed_product_is_one_changed_package() {
        let before = document(&[]);
        let mut after = before.clone();
        after["metadata"]["component"]["name"] = "Router".into();
        let changes = changes(&before, &after);
        assert_eq!(changes.changed_count, 1);
        assert_eq!(changes.changed[0].name, "Router");
        let renamed = value(ChangedPackageField::Name, Some("Gateway"), Some("Router"));
        assert_eq!(changes.changed[0].values, [renamed]);
    }

    #[test]
    fn long_lists_are_shortened_and_the_count_is_exact() {
        let packages: Vec<Value> = (0..250)
            .map(|number| package(&format!("package-{number:03}"), "1"))
            .collect();
        let changes = changes(&document(&[]), &document(&packages));
        assert_eq!(changes.added.len(), MAX_LISTED_PACKAGES);
        assert_eq!(changes.added_count, 250);
        assert_eq!(changes.added[0].name, "package-000");
    }
}
