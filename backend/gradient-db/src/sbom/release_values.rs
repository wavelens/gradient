/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::sync::Arc;

use gradient_sbom::{
    AnswerField, BillOfMaterials, DocumentFields, LicenseOrCreatorSuggestion, OpenQuestion,
    PRODUCT_ANSWER_KEY, UnreadLockFileReason, write_cyclonedx_json,
};
use gradient_sbom_wasm::program_and_readers_hash;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};
use sha2::{Digest, Sha256};
use tracing::warn;

use super::publish::load_newest_published_sbom;
use super::{SbomPurpose, load_release_inputs, sbom_zstd, write_merged_sbom};
use crate::product_releases::LOCK_READER_TIMED_OUT;

const MAX_COUNTED_RULE_VERSIONS: usize = 8;

crate::sql! {
    RELEASE_DEPENDENCIES =
        "WITH wanted AS (SELECT r.id, p.name, t.project, t.repository \
             FROM product_release r JOIN product p ON p.id = r.product JOIN task t ON t.id = p.task \
             WHERE r.id = ANY($1::uuid[])), \
         answer AS (SELECT a.id, a.project, a.release FROM package_field_override a \
             LEFT JOIN package_field_override newer ON newer.id = a.replaced_by \
             WHERE a.project IN (SELECT project FROM wanted) AND a.undone_at IS NULL \
               AND (a.release IS NULL OR a.release = ANY($1::uuid[])) \
               AND (a.replaced_by IS NULL OR newer.undone_at IS NOT NULL)), \
         project_wide AS (SELECT o.project, jsonb_build_array( \
                 (SELECT string_agg(a.id::text, ',' ORDER BY a.id) FROM answer a \
                  WHERE a.project = o.project AND a.release IS NULL), \
                 (SELECT to_jsonb(m) FROM manufacturer m WHERE m.project = o.project), \
                 (SELECT string_agg(md5(l::text), ',' ORDER BY l.id) FROM custom_license l \
                  WHERE l.project = o.project), \
                 (SELECT string_agg(md5(f::text), ',' ORDER BY f.file_pattern) FROM project_file_pattern f \
                  WHERE f.project = o.project), \
                 (SELECT string_agg(l.id::text || ':' || l.revision, ',' ORDER BY l.id) FROM lock_file_parser l \
                  WHERE l.project = o.project)) AS settings \
             FROM (SELECT DISTINCT project FROM wanted) o) \
         SELECT w.id, jsonb_build_array(w.name, w.repository, o.settings, \
             (SELECT string_agg(a.id::text, ',' ORDER BY a.id) FROM answer a WHERE a.release = w.id), \
             (SELECT max(s.document_version) FROM released_sbom s WHERE s.release = w.id))::text AS dependencies \
         FROM wanted w JOIN project_wide o ON o.project = w.project",
        params = [NewUuids(64)],
        tier = Sweep;
}

pub fn open_questions_can_change(numbers_key: Option<&str>) -> bool {
    numbers_key.is_none_or(|key| key == LOCK_READER_TIMED_OUT)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSbomValues {
    pub open_question_keys: Vec<String>,
    pub all_packages_known: bool,
    pub changed_since_published: Option<bool>,
    pub numbers_key: Option<String>,
    pub unread_lock_files_without_questions: bool,
    pub busy_server_unread: bool,
}

pub async fn hash_release_dependencies<C: ConnectionTrait>(
    db: &C,
    releases: &[MProductRelease],
) -> Result<HashMap<ProductReleaseId, String>, DbErr> {
    let ids: Vec<uuid::Uuid> = releases.iter().map(|r| r.id.into_inner()).collect();
    let rows = db
        .query_all_raw(RELEASE_DEPENDENCIES.bind([ids.into()]))
        .await?;
    let mut dependencies: HashMap<ProductReleaseId, String> = HashMap::new();
    for row in rows {
        let id = ProductReleaseId::new(row.try_get("", "id")?);
        dependencies.insert(id, row.try_get("", "dependencies")?);
    }
    Ok(releases
        .iter()
        .filter_map(|release| {
            let others = dependencies.get(&release.id)?;
            Some((
                release.id,
                release_hash(env!("BUILTIN_SBOM_RULES_HASH"), release, others),
            ))
        })
        .collect())
}

pub struct ChangeKeyParts<'k> {
    pub dependencies: &'k str,
    pub unread_lock_files_checksum: &'k str,
}

/// The key has three parts separated by dashes. The first part is a hash of all dependencies in the SBOM, with a `reading:` prefix when the server was still loading packages. The second part is a checksum of the lock files without a package list, each with the reason. A page with packages from other lock files gets a different key. The third part is a hash of the packages on the page.
pub fn split_change_key(key: &str) -> ChangeKeyParts<'_> {
    let mut parts = key.splitn(3, '-');
    ChangeKeyParts {
        dependencies: parts.next().unwrap_or_default(),
        unread_lock_files_checksum: parts.next().unwrap_or_default(),
    }
}

fn release_hash(sbom_rules: &str, release: &MProductRelease, other_dependencies: &str) -> String {
    let rules = serde_json::json!([
        env!("CARGO_PKG_VERSION"),
        sbom_rules,
        hex::encode(program_and_readers_hash()),
    ]);
    let dependencies = serde_json::json!([
        release.evaluation,
        release.sbom_evaluation,
        release.packages,
        release.version,
        release.exchange_reason,
        other_dependencies,
    ]);
    let (dependencies, rules) = (sha256_hex(&dependencies), sha256_hex(&rules));
    format!("{dependencies}:{rules}")
}

pub fn is_counted_with_rules_of(numbers_key: Option<&str>, own_hash: &str) -> bool {
    let counted = numbers_key.and_then(|key| key.split_once(':'));
    counted.zip(own_hash.split_once(':')).is_some_and(
        |((counted, versions), (dependencies, own_rules))| {
            counted == dependencies && versions.split(',').any(|rules| rules == own_rules)
        },
    )
}

/// Servers with different rules can run at once. The key lists the rules of every finished count, so each version counts only once.
pub fn keep_counted_rule_versions(new_key: String, stored_key: Option<&str>) -> String {
    let stored = stored_key.and_then(|key| key.split_once(':'));
    let Some(((dependencies, own_rules), (_, versions))) = new_key
        .split_once(':')
        .zip(stored)
        .filter(|(new, stored)| new.0 == stored.0)
    else {
        return new_key;
    };
    let earlier = versions.split(',').filter(|rules| *rules != own_rules);
    let versions: Vec<&str> = std::iter::once(own_rules)
        .chain(earlier)
        .take(MAX_COUNTED_RULE_VERSIONS)
        .collect();
    format!("{dependencies}:{}", versions.join(","))
}

fn sha256_hex(parts: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(parts.to_string()))
}

pub async fn merge_release_sbom<C>(
    db: &C,
    mapping: &Arc<dyn StorePathMapping>,
    release: &MProductRelease,
) -> Result<Option<StoredSbomValues>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let hashes = hash_release_dependencies(db, std::slice::from_ref(release)).await?;
    let Some(numbers_key) = hashes.into_values().next() else {
        return Ok(None);
    };
    let Some(input) = load_release_inputs(db, mapping, SbomPurpose::Release(release)).await? else {
        return Ok(None);
    };
    let published = load_newest_published_sbom(db, release.id).await?;
    let busy_server_unread = (input.lock_packages.iter())
        .any(|(_, read)| *read == Err(UnreadLockFileReason::ReaderBusy));
    let release = release.clone();
    let values = write_merged_sbom(input, move |bom| {
        let changed = published.map(|published| differs_from_published(bom, &published, &release));
        let has_unread = bom.unread_lock_paths().next().is_some();
        let has_timed_out = !bom.timed_out_lock_paths.is_empty();
        let read_key = match has_timed_out {
            true => LOCK_READER_TIMED_OUT.to_owned(),
            false => numbers_key,
        };
        StoredSbomValues {
            open_question_keys: open_question_keys(bom, release.product),
            all_packages_known: bom.closure_known,
            changed_since_published: changed,
            numbers_key: (!has_unread).then_some(read_key),
            unread_lock_files_without_questions: has_unread,
            busy_server_unread: busy_server_unread && has_unread,
        }
    });
    Ok(Some(values.await?))
}

pub fn newest_published_fields(
    release: &MProductRelease,
    published: &MReleasedSbom,
) -> DocumentFields {
    DocumentFields {
        serial: release.serial,
        document_version: published.document_version.unsigned_abs(),
        created: published.published_at.and_utc(),
        draft: false,
        reason_for_missing: published.reason.clone(),
        exchange_reason: release.exchange_reason.clone(),
        server_version: published.server_version.clone(),
    }
}

fn differs_from_published(
    bom: &BillOfMaterials,
    published: &MReleasedSbom,
    release: &MProductRelease,
) -> bool {
    let fields = newest_published_fields(release, published);
    let is_equal = write_cyclonedx_json(bom, &fields)
        .map_err(io::Error::other)
        .and_then(|current| {
            sbom_zstd::compressed_file_matches_bytes(&published.cyclonedx, &current)
        });
    !is_equal.unwrap_or_else(|error| {
        warn!(%error, release = %release.id, "Failed to compare a release with its published SBOM. The release shows as modified after publication.");
        false
    })
}

pub fn open_question_keys(bom: &BillOfMaterials, product: ProductId) -> Vec<String> {
    let keys: BTreeSet<String> = open_questions_with_hashes(bom, product)
        .map(|(_, hash)| hash)
        .collect();
    keys.into_iter().collect()
}

/// Multiple versions of a package can have the same question. One answer can close the question for all versions, so the question count is one.
pub fn merge_open_question_versions(
    bom: &BillOfMaterials,
    product: ProductId,
) -> Vec<OpenQuestion> {
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<OpenQuestion> = Vec::new();
    for (question, hash) in open_questions_with_hashes(bom, product) {
        match positions.entry(hash) {
            Entry::Vacant(position) => {
                position.insert(merged.len());
                merged.push(question.clone());
            }
            Entry::Occupied(position) => {
                let first = &mut merged[*position.get()];
                let asked = question.asked_package_ids().map(str::to_owned);
                first.other_package_ids.extend(asked);
                let same = question.same_license_file.iter().cloned();
                first.same_license_file.extend(same);
                first
                    .suggestions
                    .extend(question.suggestions.iter().cloned());
                let missing = question.missing_dependency_names.iter().cloned();
                first.missing_dependency_names.extend(missing);
            }
        }
    }
    let shareable_licenses: HashMap<String, _> = merged
        .iter()
        .filter(|question| question.field == AnswerField::License && !question.suggestions_differ())
        .flat_map(|question| {
            let licenses = question.suggestion_values();
            question
                .asked_package_ids()
                .map(move |id| (id.to_owned(), licenses.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    for question in &mut merged {
        let own_licenses = shareable_licenses.get(&question.package);
        question
            .same_license_file
            .retain(|id| own_licenses.is_some() && shareable_licenses.get(id) == own_licenses);
        let mut ids = HashSet::from([question.package.clone()]);
        let mut is_new = |id: &String| ids.insert(id.clone());
        question.other_package_ids.retain(&mut is_new);
        question.same_license_file.retain(&mut is_new);
        let mut names = HashSet::new();
        question
            .missing_dependency_names
            .retain(|name| names.insert(name.clone()));
        question
            .suggestions
            .sort_by_key(LicenseOrCreatorSuggestion::sort_key);
        let mut suggested = HashSet::new();
        question
            .suggestions
            .retain(|found| suggested.insert((found.value.clone(), found.found_in.clone())));
    }
    merged
}

fn open_questions_with_hashes(
    bom: &BillOfMaterials,
    product: ProductId,
) -> impl Iterator<Item = (&OpenQuestion, String)> {
    let packages: HashMap<&str, &gradient_sbom::PackageOrFile> = bom
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package))
        .collect();
    bom.questions.iter().map(move |question| {
        let package = packages.get(&*question.package).copied();
        (question, open_question_hash(question, package, product))
    })
}

fn open_question_hash(
    question: &OpenQuestion,
    package: Option<&gradient_sbom::PackageOrFile>,
    product: ProductId,
) -> String {
    let kind = format!("{:?}", question.kind);
    let kind = kind.split(' ').next().unwrap_or_default();
    let answer_key = package.map_or(&*question.package, |package| &*package.answer_key);
    let asked_product = (answer_key == PRODUCT_ANSWER_KEY).then_some(product);
    let current_text = package.map(|package| question_current_text(question, package));
    sha256_hex(&serde_json::json!([
        kind,
        format!("{:?}", question.field),
        answer_key,
        asked_product,
        question.question,
        current_text
    ]))
}

fn question_current_text(
    question: &OpenQuestion,
    package: &gradient_sbom::PackageOrFile,
) -> serde_json::Value {
    let current = &package.current_texts;
    match question.field {
        AnswerField::License => current.license.as_str().into(),
        AnswerField::Contents => {
            let contents = question
                .question
                .as_ref()
                .and_then(|name| current.contents.get(name));
            contents
                .map(|contents| {
                    serde_json::json!([contents.text, contents.unread_lines, current.version])
                })
                .unwrap_or_default()
        }
        AnswerField::Version => serde_json::json!(&current.version_places[..]),
        AnswerField::SourceUrl
        | AnswerField::AddedPackages
        | AnswerField::Purl
        | AnswerField::Cpe => serde_json::json!(current.version),
        AnswerField::Name
        | AnswerField::Creator
        | AnswerField::DeclaredLicense
        | AnswerField::Included => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_open_question_count_key_changes_with_sbom_rules_at_the_same_version() {
        let release = MProductRelease::default();
        let current = env!("BUILTIN_SBOM_RULES_HASH");
        assert_ne!(
            release_hash(current, &release, ""),
            release_hash("rules of an older program", &release, "")
        );
        assert_eq!(current.len(), 64);
    }

    #[test]
    fn two_server_versions_count_a_release_once_each() {
        let release = MProductRelease::default();
        let [old, new] = ["old rules", "new rules"].map(|rules| release_hash(rules, &release, ""));
        assert!(!is_counted_with_rules_of(None, &new));
        assert!(!is_counted_with_rules_of(Some(LOCK_READER_TIMED_OUT), &new));
        assert!(!is_counted_with_rules_of(Some(&old), &new));

        let both = keep_counted_rule_versions(new.clone(), Some(&old));
        for own in [&old, &new] {
            assert!(is_counted_with_rules_of(Some(&both), own));
            assert_eq!(keep_counted_rule_versions(own.clone(), Some(own)), *own);
        }

        let changed = release_hash("new rules", &release, "another answer");
        assert!(!is_counted_with_rules_of(Some(&both), &changed));
        assert_eq!(
            keep_counted_rule_versions(changed.clone(), Some(&both)),
            changed
        );
        let timed_out = LOCK_READER_TIMED_OUT.to_owned();
        assert_eq!(
            keep_counted_rule_versions(timed_out.clone(), Some(&both)),
            timed_out
        );

        let many = (0..20).fold(old, |stored, version| {
            let rules = format!("rules {version}");
            keep_counted_rule_versions(release_hash(&rules, &release, ""), Some(&stored))
        });
        assert_eq!(many.split(',').count(), MAX_COUNTED_RULE_VERSIONS);
    }
}
