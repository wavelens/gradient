/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use gradient_types::*;
use gradient_util::store_path::strip_store_prefix;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter,
    Statement, Value,
};

pub use gradient_entity::package_read_paths::StorePathRole;

use crate::derivation_texts::derivation_text_is_readable_by_project_sql;
use crate::store_path_content_variant_reader_choice::single_cached_path_sql_for_project_and_store_hash;
use crate::store_path_content_variant_trust::{
    STORE_PATH_HASH_FROM_REFERENCE_TOKEN_SQL_EXPRESSION, project_trusts_content_variant_exists_sql,
};

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct SbomStorePath {
    pub hash: String,
    pub package: String,
    pub derivation: DerivationId,
    pub cached_path: Option<CachedPathId>,
    pub role: StorePathRole,
    pub source_attribute: Option<String>,
}

#[derive(FromQueryResult)]
struct SourceFolderSymlinkTargetWithHash {
    found_in: String,
    derivation: Option<DerivationId>,
    source_attribute: Option<String>,
    hash: String,
    package: String,
    cached_path: Option<CachedPathId>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct SourceFolderSymlinkOrigin {
    derivation: DerivationId,
    source_attribute: Option<String>,
    hash: String,
}

const PROJECT: &str = "(SELECT evaluated.project FROM evaluated)";
const EVALUATED: &str = "evaluated AS MATERIALIZED ( \
       SELECT t.project, e.flake_source FROM evaluation e JOIN task t ON t.id = e.task \
       WHERE e.id = $1)";
const START_DERIVATIONS_SQL: &str = "selected_entry AS MATERIALIZED ( \
       SELECT ep.id, ep.derivation FROM sbom_evaluation_entry_point selected \
       JOIN entry_point ep ON ep.id = selected.entry_point \
       WHERE selected.evaluation = $1)";
const START_DERIVATIONS_BY_PARAMETER_IDS: &str = "selected_entry AS MATERIALIZED ( \
       SELECT wanted.id, wanted.id AS derivation FROM unnest($2::uuid[]) wanted(id))";
const PACKAGE_FROM_REFERENCE_TOKEN: &str =
    "substr(regexp_replace(r.token, '^/nix/store/', ''), 34)";

crate::sql_fn! {
    SBOM_STORE_PATHS_QUERY = || store_paths_sql(START_DERIVATIONS_SQL),
        params = [EvaluationId],
        tier = Sweep;

    DERIVATION_STORE_PATHS_QUERY = || store_paths_sql(START_DERIVATIONS_BY_PARAMETER_IDS),
        params = [EvaluationId, DerivationIds(1)],
        tier = Sweep;

    STORE_PATH_BELONGS_TO_DERIVATION_QUERY = || format!(
        "WITH RECURSIVE {EVALUATED}, {START_DERIVATIONS_SQL}, \
         named(hash) AS ( \
           SELECT $3::text \
           UNION \
           SELECT folder.hash FROM named \
           JOIN sbom_symlink_target_paths target ON target.hash = named.hash \
           JOIN cached_path folder ON folder.id = target.cached_path \
           WHERE {trusted}), \
         reached(hash) AS ( \
           SELECT o.hash FROM derivation_output o WHERE o.derivation = $2 AND o.hash IS NOT NULL \
           UNION \
           SELECT referenced.hash FROM reached \
           CROSS JOIN LATERAL ({reached_copy}) copy \
           CROSS JOIN LATERAL ({references_of_reached}) referenced \
           WHERE (SELECT coalesce(bool_or(produced.derivation = $2), true) \
                  FROM derivation_output produced WHERE produced.hash = reached.hash)) \
         SELECT EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = $2 AND o.hash = $3) \
             OR EXISTS (SELECT 1 FROM evaluated \
                        WHERE evaluated.flake_source LIKE '/nix/store/' || $3 || '-%' \
                          AND EXISTS (SELECT 1 FROM selected_entry WHERE selected_entry.derivation = $2)) \
             OR EXISTS (SELECT 1 FROM named \
                        JOIN package_read_paths read_path ON read_path.project = {PROJECT} \
                          AND read_path.derivation = $2 AND read_path.hash = named.hash \
                        WHERE read_path.role = {source} \
                           OR (read_path.hash = $3 AND read_path.role <> {unread})) \
             OR EXISTS (SELECT 1 FROM reached WHERE reached.hash = $3) AS belongs",
        reached_copy = trusted_copy_sql("reached.hash"),
        references_of_reached = referenced_store_paths_query("reached.hash", "copy"),
        trusted = project_trusts_content_variant_exists_sql("folder.id", PROJECT),
        source = i16::from(StorePathRole::Source),
        unread = i16::from(StorePathRole::StaticallyLinkedPackage),
    ),
        params = [EvaluationId, DerivationId, CachedPathHash];

    OUTPUT_CACHED_PATH_IDS_QUERY = || format!(
        "SELECT cp.id FROM cached_path cp \
         JOIN evaluation e ON e.id = $4 \
         JOIN task t ON t.id = e.task \
         WHERE cp.hash = $1 AND cp.package = $2 AND cp.nar_hash = $3 AND {readable}",
        readable = project_trusts_content_variant_exists_sql("cp.id", "t.project"),
    ),
        params = [CachedPathHash, Text("hello"), Text("sha256:0"), EvaluationId];
}

fn trusted_copy_sql(hash: &str) -> String {
    single_cached_path_sql_for_project_and_store_hash(hash, PROJECT)
}

fn archive_or_image_without_other_paths(hash: &str, copy: &str) -> String {
    format!(
        "CASE WHEN EXISTS (SELECT 1 FROM unnest(string_to_array({copy}.\"references\", ' ')) r(token) \
                           WHERE r.token <> '' AND {STORE_PATH_HASH_FROM_REFERENCE_TOKEN_SQL_EXPRESSION} <> {hash}) \
         THEN false \
         ELSE EXISTS (SELECT 1 FROM nar_file_kind kind WHERE kind.cached_path = {copy}.id AND kind.archive) END"
    )
}

fn referenced_store_paths_query(hash: &str, copy: &str) -> String {
    let named_by = |references: &str| {
        format!(
            "SELECT {STORE_PATH_HASH_FROM_REFERENCE_TOKEN_SQL_EXPRESSION} AS hash, \
                    {PACKAGE_FROM_REFERENCE_TOKEN} AS package \
             FROM unnest(string_to_array({references}, ' ')) r(token) WHERE r.token <> ''"
        )
    };
    format!(
        "{direct} UNION ALL \
         SELECT listed.hash, listed.package \
         FROM (SELECT list.hash FROM derivation_output image_output \
               JOIN package_read_paths list ON list.project = {PROJECT} \
                 AND list.derivation = image_output.derivation AND list.role = {list_role} \
               WHERE image_output.hash = {hash} AND {hides_references} OFFSET 0) package_list \
         CROSS JOIN LATERAL ({list_copy}) list_copy \
         CROSS JOIN LATERAL ({from_list}) listed",
        direct = named_by(&format!("{copy}.\"references\"")),
        from_list = named_by("list_copy.\"references\""),
        list_role = i16::from(StorePathRole::ImagePackageList),
        hides_references = archive_or_image_without_other_paths(hash, copy),
        list_copy = trusted_copy_sql("package_list.hash"),
    )
}

/// The build status can change during an evaluation run. The derivation of the job doesn't change. The selection therefore doesn't look at the build status.
pub(super) fn select_derivation_sql(hash: &str, project: &str) -> String {
    format!(
        "SELECT produced.derivation FROM derivation_output produced \
         JOIN derivation producer ON producer.id = produced.derivation \
         WHERE produced.hash = {hash} \
         ORDER BY (EXISTS (SELECT 1 FROM derivation_text_producer text_producer \
                           WHERE text_producer.derivation = producer.id AND {readable_text}) \
                   OR EXISTS ({drv_copy})) DESC, produced.derivation LIMIT 1",
        readable_text = derivation_text_is_readable_by_project_sql("text_producer", project),
        drv_copy = single_cached_path_sql_for_project_and_store_hash("producer.hash", project),
    )
}

fn store_paths_sql(start_derivations: &str) -> String {
    format!(
        "WITH RECURSIVE {EVALUATED}, {start_derivations}, \
         entry_output AS MATERIALIZED ( \
           SELECT o.hash, min(o.package) AS package, min(o.derivation::text)::uuid AS derivation \
           FROM (SELECT DISTINCT derivation FROM selected_entry) entry \
           JOIN derivation_output o ON o.derivation = entry.derivation \
           LEFT JOIN derivation_build b ON b.derivation = entry.derivation \
           WHERE o.hash IS NOT NULL AND o.name <> ALL(coalesce(b.unneeded_outputs, '{{}}')) \
           GROUP BY o.hash), \
         reached(hash) AS ( \
           SELECT hash FROM entry_output \
           UNION \
           SELECT referenced.hash FROM reached \
           CROSS JOIN LATERAL ({reached_copy}) copy \
           CROSS JOIN LATERAL ({references_of_reached}) referenced), \
         shipped AS MATERIALIZED ( \
           SELECT reached.hash, copy.id, coalesce(copy.package, entry_output.package) AS package, \
                  copy.\"references\", coalesce(entry_output.derivation, picked.derivation) AS derivation \
           FROM reached \
           LEFT JOIN entry_output ON entry_output.hash = reached.hash \
           LEFT JOIN LATERAL ({reached_copy}) copy ON true \
           LEFT JOIN LATERAL ({pick}) picked ON true), \
         named_reference AS MATERIALIZED ( \
           SELECT shipped.hash AS referrer, referenced.hash, referenced.package \
           FROM shipped CROSS JOIN LATERAL ({references_of_shipped}) referenced \
           WHERE referenced.hash IN (SELECT incomplete.hash FROM shipped incomplete \
                                     WHERE incomplete.derivation IS NULL OR incomplete.package IS NULL)), \
         referring_derivation(hash, derivation) AS ( \
           SELECT shipped.hash, shipped.derivation FROM shipped WHERE shipped.derivation IS NOT NULL \
           UNION \
           SELECT target.hash, referring_derivation.derivation FROM referring_derivation \
           JOIN named_reference ON named_reference.referrer = referring_derivation.hash \
           JOIN shipped target ON target.hash = named_reference.hash AND target.derivation IS NULL), \
         owner AS MATERIALIZED ( \
           SELECT hash, min(derivation::text)::uuid AS derivation FROM referring_derivation GROUP BY hash), \
         shipped_sibling AS MATERIALIZED ( \
           SELECT DISTINCT sibling.hash FROM shipped CROSS JOIN LATERAL ( \
             SELECT other.hash FROM derivation_output produced \
             JOIN derivation_output other ON other.derivation = produced.derivation \
             WHERE produced.hash = shipped.hash AND other.hash IS NOT NULL OFFSET 0) sibling), \
         read_path AS MATERIALIZED ( \
           SELECT named.* \
           FROM (SELECT DISTINCT derivation FROM shipped WHERE derivation IS NOT NULL) package \
           CROSS JOIN LATERAL (SELECT p.* FROM package_read_paths p \
                               WHERE p.project = {PROJECT} AND p.derivation = package.derivation OFFSET 0) named \
           WHERE (named.role <> {library} OR named.hash NOT IN (SELECT hash FROM shipped_sibling)) \
             AND (named.role <> {image_list} OR EXISTS ( \
                    SELECT 1 FROM shipped WHERE shipped.derivation = named.derivation AND {hides_references}))), \
         candidate AS ( \
           SELECT shipped.hash, \
                  coalesce(shipped.package, (SELECT min(named_reference.package) FROM named_reference \
                                             WHERE named_reference.hash = shipped.hash)) AS package, \
                  owner.derivation, {shipped_role}::int2 AS role, NULL::text AS source_attribute \
           FROM shipped JOIN owner ON owner.hash = shipped.hash \
           UNION ALL \
           SELECT split_part(source.name, '-', 1), substr(source.name, 34), \
                  (SELECT derivation FROM selected_entry ORDER BY id LIMIT 1), {flake_source}::int2, NULL \
           FROM (SELECT regexp_replace(flake_source, '^/nix/store/', '') AS name FROM evaluated \
                 WHERE flake_source IS NOT NULL AND EXISTS (SELECT 1 FROM selected_entry)) source \
           UNION ALL \
           SELECT hash, package, derivation, role, source_attribute FROM read_path), \
         chosen AS MATERIALIZED ( \
           SELECT DISTINCT ON (hash) * FROM candidate \
           ORDER BY hash, role, derivation, source_attribute), \
         source_package AS MATERIALIZED ( \
           SELECT DISTINCT ON (hash) hash, derivation, source_attribute FROM read_path \
           WHERE role = {source} ORDER BY hash, derivation, source_attribute), \
         source_folder(hash) AS ( \
           SELECT hash FROM source_package \
           UNION \
           SELECT target.hash FROM source_folder \
           CROSS JOIN LATERAL ({folder_copy}) copy \
           JOIN sbom_symlink_target_paths target ON target.cached_path = copy.id) \
         SELECT chosen.hash, chosen.package, chosen.derivation, copy.id AS cached_path, chosen.role, \
                chosen.source_attribute, NULL::text AS found_in \
         FROM chosen LEFT JOIN LATERAL ({chosen_copy}) copy ON true \
         UNION ALL \
         SELECT target.hash, target.package, source_package.derivation, target_copy.id, {source}::int2, \
                source_package.source_attribute, source_folder.hash \
         FROM source_folder \
         LEFT JOIN source_package ON source_package.hash = source_folder.hash \
         CROSS JOIN LATERAL ({folder_copy}) copy \
         CROSS JOIN LATERAL ( \
           SELECT DISTINCT ON (link.hash) link.hash, named.package FROM sbom_symlink_target_paths link \
           JOIN (SELECT {STORE_PATH_HASH_FROM_REFERENCE_TOKEN_SQL_EXPRESSION} AS hash, \
                        {PACKAGE_FROM_REFERENCE_TOKEN} AS package \
                 FROM unnest(string_to_array(copy.\"references\", ' ')) r(token)) named ON named.hash = link.hash \
           WHERE link.cached_path = copy.id AND link.hash <> source_folder.hash) target \
         LEFT JOIN LATERAL ({target_copy}) target_copy ON true",
        reached_copy = trusted_copy_sql("reached.hash"),
        references_of_reached = referenced_store_paths_query("reached.hash", "copy"),
        pick = select_derivation_sql("reached.hash", PROJECT),
        references_of_shipped = referenced_store_paths_query("shipped.hash", "shipped"),
        hides_references = archive_or_image_without_other_paths("shipped.hash", "shipped"),
        folder_copy = trusted_copy_sql("source_folder.hash"),
        chosen_copy = trusted_copy_sql("chosen.hash"),
        target_copy = trusted_copy_sql("target.hash"),
        shipped_role = i16::from(StorePathRole::Shipped),
        flake_source = i16::from(StorePathRole::FlakeSource),
        image_list = i16::from(StorePathRole::ImagePackageList),
        source = i16::from(StorePathRole::Source),
        library = i16::from(StorePathRole::LinkedLibrary),
    )
}

pub async fn project_cannot_read_any_store_paths<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    let paths = sbom_store_paths(db, evaluation).await?;
    let shipped = paths
        .into_iter()
        .filter(|path| path.role == StorePathRole::Shipped);
    let mut hashes = Vec::new();
    for path in shipped {
        if path.cached_path.is_some() {
            return Ok(false);
        }
        hashes.push(path.hash);
    }
    for chunk in hashes.chunks(crate::IN_CHUNK_SIZE) {
        let stored_for_others = ECachedPath::find()
            .filter(CCachedPath::Hash.is_in(chunk))
            .count(db)
            .await?;
        if stored_for_others > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn sbom_store_paths<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<SbomStorePath>, DbErr> {
    store_paths(
        db,
        SBOM_STORE_PATHS_QUERY.bind([evaluation.into_inner().into()]),
    )
    .await
}

pub async fn derivation_store_paths<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    start_derivations: &[DerivationId],
) -> Result<Vec<SbomStorePath>, DbErr> {
    let start_derivations: Vec<uuid::Uuid> = start_derivations
        .iter()
        .map(|derivation| derivation.into_inner())
        .collect();
    store_paths(
        db,
        DERIVATION_STORE_PATHS_QUERY
            .bind([evaluation.into_inner().into(), start_derivations.into()]),
    )
    .await
}

async fn store_paths<C: ConnectionTrait>(
    db: &C,
    query: Statement,
) -> Result<Vec<SbomStorePath>, DbErr> {
    let mut paths = BTreeMap::new();
    let mut links: HashMap<String, Vec<SourceFolderSymlinkTargetWithHash>> = HashMap::new();
    for row in db.query_all_raw(query).await? {
        if row.try_get::<Option<String>>("", "found_in")?.is_some() {
            let link = SourceFolderSymlinkTargetWithHash::from_query_result(&row, "")?;
            links.entry(link.found_in.clone()).or_default().push(link);
        } else {
            let path = SbomStorePath::from_query_result(&row, "")?;
            paths.insert(path.hash.clone(), path);
        }
    }
    add_paths_from_symlinked_folders(&mut paths, links);
    Ok(paths.into_values().collect())
}

fn add_paths_from_symlinked_folders(
    paths: &mut BTreeMap<String, SbomStorePath>,
    mut links: HashMap<String, Vec<SourceFolderSymlinkTargetWithHash>>,
) {
    let folders: BTreeSet<SourceFolderSymlinkOrigin> = links
        .values()
        .filter_map(|links| links.first())
        .filter_map(|link| {
            Some(SourceFolderSymlinkOrigin {
                derivation: link.derivation?,
                source_attribute: link.source_attribute.clone(),
                hash: link.found_in.clone(),
            })
        })
        .collect();
    let mut folders = VecDeque::from_iter(folders);
    while let Some(folder) = folders.pop_front() {
        for link in links.remove(&folder.hash).unwrap_or_default() {
            let attribute = folder.source_attribute.as_ref();
            let source_attribute = attribute
                .map(|attribute| format!("{attribute}/{}", strip_package_version(&link.package)));
            folders.push_back(SourceFolderSymlinkOrigin {
                derivation: folder.derivation,
                source_attribute: source_attribute.clone(),
                hash: link.hash.clone(),
            });
            let listed = paths.get(&link.hash);
            if listed.is_none_or(|path| path.role > StorePathRole::Source) {
                let path = SbomStorePath {
                    derivation: folder.derivation,
                    cached_path: link.cached_path,
                    role: StorePathRole::Source,
                    source_attribute,
                    hash: link.hash,
                    package: link.package,
                };
                paths.insert(path.hash.clone(), path);
            }
        }
    }
}

pub(crate) fn strip_package_version(package: &str) -> &str {
    package
        .match_indices('-')
        .find(|(at, _)| {
            package[at + 1..]
                .chars()
                .next()
                .is_some_and(|next| !next.is_alphabetic())
        })
        .map_or(package, |(at, _)| &package[..at])
}

pub async fn project_for_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Option<ProjectId>, DbErr> {
    let Some(task) = super::task_of(db, evaluation).await? else {
        return Ok(None);
    };
    Ok(ETask::find_by_id(task)
        .one(db)
        .await?
        .map(|task| task.project))
}

pub async fn store_path_in_derivation_job<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
    hash: &str,
) -> Result<bool, DbErr> {
    db.query_one_raw(STORE_PATH_BELONGS_TO_DERIVATION_QUERY.bind([
        Value::from(evaluation.into_inner()),
        Value::from(derivation.into_inner()),
        Value::from(hash),
    ]))
    .await?
    .map_or(Ok(false), |row| row.try_get("", "belongs"))
}

pub(super) async fn trusted_report_copy_ids<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
    store_path: &str,
    nar_hash: &str,
) -> Result<Vec<uuid::Uuid>, DbErr> {
    let Some((hash, package)) = strip_store_prefix(store_path).split_once('-') else {
        return Ok(Vec::new());
    };
    let copies: Vec<uuid::Uuid> = db
        .query_all_raw(OUTPUT_CACHED_PATH_IDS_QUERY.bind([
            Value::from(hash),
            Value::from(package),
            Value::from(nar_hash),
            Value::from(evaluation.into_inner()),
        ]))
        .await?
        .iter()
        .map(|row| row.try_get("", "id"))
        .collect::<Result<_, _>>()?;
    if copies.is_empty() || store_path_in_derivation_job(db, evaluation, derivation, hash).await? {
        return Ok(copies);
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_name_ends_before_its_version() {
        for (package, name) in [
            ("ring-0.17.8", "ring"),
            ("proc-macro2-1.0.86", "proc-macro2"),
            ("source", "source"),
            ("vendor-registry", "vendor-registry"),
        ] {
            assert_eq!(strip_package_version(package), name);
        }
    }
}
