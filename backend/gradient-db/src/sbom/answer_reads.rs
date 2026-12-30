/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_api_types::PackageField;
use gradient_sbom::PackageFieldOverride;
use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

use super::answer_releases::applies_to_one_release;
use super::stored_fact_queries::{
    load_effective_answers, load_file_texts_by_sha256, package_field_from_answer,
};

#[derive(Debug, Clone, FromQueryResult)]
pub struct AnswerSaveRecord {
    pub answer_group_id: Uuid,
    pub created_at: chrono::NaiveDateTime,
    pub created_by: Option<String>,
    pub undone_at: Option<chrono::NaiveDateTime>,
    pub undone_by: Option<String>,
    pub releases: Vec<Uuid>,
    pub answer_key: String,
    pub field: PackageField,
    pub question: Option<String>,
    /// Lists of packages contain only their number of packages.
    pub value: serde_json::Value,
    pub reason: Option<String>,
}

crate::sql! {
    ANSWER_GROUPS_QUERY =
        "WITH saved AS ( \
             SELECT answer_group_id, min(created_at) AS saved_at FROM package_field_override \
             WHERE project = $1 AND (release IS NULL OR release = $2) \
             GROUP BY answer_group_id), \
         page AS ( \
             SELECT saved.answer_group_id, saved.saved_at FROM saved \
             WHERE $3::uuid IS NULL OR (saved.saved_at, saved.answer_group_id) < \
                 (SELECT last.saved_at, last.answer_group_id FROM saved last \
                  WHERE last.answer_group_id = $3::uuid) \
             ORDER BY saved.saved_at DESC, saved.answer_group_id DESC LIMIT $4) \
         SELECT answer.answer_group_id, answer.created_at, author.username AS created_by, \
                answer.undone_at, undoing.username AS undone_by, answer.answer_key, \
                ARRAY(SELECT DISTINCT stored.release FROM package_field_override stored \
                      WHERE stored.answer_group_id = page.answer_group_id \
                        AND stored.release IS NOT NULL) AS releases, \
                answer.field, answer.question, answer.reason, \
                CASE \
                    WHEN answer.value->'uploaded_sbom' IS NOT NULL THEN jsonb_build_object( \
                        'uploaded_sbom', jsonb_array_length(answer.value#>'{uploaded_sbom,packages}')) \
                    WHEN answer.value->'packages' IS NOT NULL THEN \
                        jsonb_build_object('packages', jsonb_array_length(answer.value->'packages')) \
                    WHEN jsonb_typeof(answer.value) = 'array' THEN \
                        jsonb_build_object('packages', jsonb_array_length(answer.value)) \
                    ELSE answer.value \
                END AS value \
         FROM page \
         JOIN package_field_override answer ON answer.answer_group_id = page.answer_group_id \
         LEFT JOIN \"user\" author ON author.id = answer.created_by \
         LEFT JOIN \"user\" undoing ON undoing.id = answer.undone_by \
         WHERE answer.project = $1 AND (answer.release IS NULL OR answer.release = $2) \
         ORDER BY page.saved_at DESC, page.answer_group_id DESC, answer.id",
        params = [ProjectId, NewUuid, NewUuid, Int(200)],
        tier = Sweep;

    ANSWERS_WITH_LICENSE_QUERY =
        "SELECT DISTINCT answer.answer_key FROM package_field_override answer \
         WHERE answer.project = $1 AND answer.undone_at IS NULL \
           AND strpos(answer.value::text, $2) > 0 \
           AND answer.value::text ~ ('(^|[^A-Za-z0-9.-])' || replace($2, '.', '\\.') \
               || '($|[^A-Za-z0-9.-])') \
         ORDER BY answer.answer_key",
        params = [ProjectId, Text("LicenseRef-Acme")],
        tier = Sweep;
}

pub async fn load_release_answer_groups<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    release: ProductReleaseId,
    before: Option<Uuid>,
    limit: u32,
) -> Result<Vec<AnswerSaveRecord>, DbErr> {
    let query = ANSWER_GROUPS_QUERY.bind([
        project.into_inner().into(),
        release.into_inner().into(),
        before.into(),
        i64::from(limit).into(),
    ]);
    AnswerSaveRecord::find_by_statement(query).all(db).await
}

pub async fn load_active_release_only_answers<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    release: ProductReleaseId,
) -> Result<Vec<PackageFieldOverride>, DbErr> {
    let mut answers = load_effective_answers(db, project, release).await?;
    answers.retain(|answer| {
        applies_to_one_release(&answer.answer_key, package_field_from_answer(answer.field))
    });
    Ok(answers)
}

pub async fn packages_using_custom_license<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    license_ref: &str,
) -> Result<Vec<String>, DbErr> {
    db.query_all_raw(
        ANSWERS_WITH_LICENSE_QUERY.bind([project.into_inner().into(), license_ref.into()]),
    )
    .await?
    .iter()
    .map(|row| row.try_get("", "answer_key"))
    .collect()
}

pub async fn load_file_texts_by_hex_sha256<C: ConnectionTrait>(
    db: &C,
    checksums: &[String],
) -> Result<HashMap<String, Vec<u8>>, DbErr> {
    let checksums = checksums.iter().filter_map(|text| hex::decode(text).ok());
    let texts = load_file_texts_by_sha256(db, checksums.collect()).await?;
    Ok(texts
        .into_iter()
        .map(|(sha256, text)| (hex::encode(sha256), text))
        .collect())
}
