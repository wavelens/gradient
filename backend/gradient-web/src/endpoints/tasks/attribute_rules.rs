/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::TaskRefusal;
use crate::api_spec::TaskPath;
use crate::audit::{Audit, changed_fields};
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::resource::Resource;
use crate::scope::{Member, Requires, TaskScope, can};
use axum::Json;
use gradient_api_types::{AttributeRulesResponse, PathRule, SetAttributeRuleRequest};
use gradient_db::attribute_build_learning::{
    AttributeLearningWithPaths, attribute_matches_auto_learn_wildcards,
    last_target_build_passed_recently, load_learning_rows_with_paths, load_missed_failure_counts,
    load_target_learning, pull_requests_may_skip_attributes, repository_key_with_flake_dir,
    set_path_rule,
};
use gradient_db::lookup::by_id;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::path_tracking::{
    MAX_PATH_ROWS_PER_ATTRIBUTE, applies_to_attribute, successful_builds_before_skip,
    validate_rule_path,
};
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use sea_orm::ConnectionTrait;

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/attribute-rules",
    operation_id = "listTaskAttributeRules",
    tag = "tasks",
    summary = "List attribute rules",
    description = "List the attributes with skip rules that Gradient learns, for each target branch, plus the latest build results of each attribute. Only attributes that match `auto_learn_wildcards` are in the list.",
    params(TaskPath),
    responses((status = OK, description = "Attribute rules", body = Vec<AttributeRulesResponse>), WebError)
)]
pub async fn get_task_attribute_rules(
    TaskScope { task, db, .. }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<AttributeRulesResponse>>>> {
    let (Some(repository_key), Ok(auto_learned)) = (
        repository_key_with_flake_dir(&task.repository),
        task.auto_learn_wildcards.join(",").parse::<Wildcard>(),
    ) else {
        return Ok(ok_json(Vec::new()));
    };
    let mut learnings =
        load_target_learning(&db.web_db, task.project, &repository_key, None).await?;
    learnings.retain(|learning| auto_learned.matches(&learning.attribute));
    let missed_failures = load_missed_failure_counts(&db.web_db, task.id).await?;
    Ok(ok_json(
        learnings
            .into_iter()
            .map(|learning| {
                let missed = missed_failures.get(&learning.id).copied();
                learning_to_response(learning, missed.unwrap_or_default())
            })
            .collect(),
    ))
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/attribute-rules/{id}",
    operation_id = "getTaskAttributeRule",
    tag = "tasks",
    summary = "List rules for attribute paths",
    description = "List the file paths that Gradient learned for one attribute, together with the rules and the build results for each path. `id` is the id from the list of attribute rules.",
    params(TaskPath, ("id" = AttributeBuildLearningId, Path)),
    responses((status = OK, description = "Path rules of the attribute", body = Vec<PathRule>), WebError)
)]
pub async fn get_attribute_rule(
    TaskScope {
        task, db, params, ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<PathRule>>>> {
    let learning = load_learning_for_task(&db.web_db, &task, params.param("id")?).await?;
    let can_skip = pull_requests_may_skip_attributes(&db.web_db, &task).await?;
    let learned = load_learning_rows_with_paths(&db.web_db, vec![learning]).await?;
    Ok(ok_json(
        learned
            .into_iter()
            .flat_map(|learned| path_rules_to_response(learned, can_skip, &task))
            .collect(),
    ))
}

#[utoipa::path(
    put,
    path = "/tasks/{project}/{task}/attribute-rules",
    operation_id = "setTaskAttributeRule",
    tag = "tasks",
    summary = "Set an attribute rule",
    description = "Set a rule for one file or directory on a single attribute.\n\nPull requests that change files under the path always build that attribute when the rule is `always_build_attribute_on_path_change`.\n\nChanges under the path don't count as a reason to build that attribute when the rule is `ignore_path_changes`.\n\nUse `decide_from_learned_results` to delete the manual rule.\n\nRules for deeper paths take precedence. The rules apply to every task in projects that use the same repository.\n\nThe task's own rules in `skip_path_rules` replace those rules for the same path. Requests for such a path return a conflict.",
    params(TaskPath),
    request_body = SetAttributeRuleRequest,
    responses((status = OK, description = "Rule saved", body = String, content_type = "application/json"), WebError)
)]
pub async fn put_attribute_rule(
    TaskScope { task, db, .. }: TaskScope<Requires<can::EditTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<SetAttributeRuleRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let path = validate_rule_path(&body.path).ok_or(TaskRefusal::InvalidRulePath)?;
    let learning = load_learning_for_task(&db.web_db, &task, body.attribute_build_learning).await?;
    if has_own_rule(&task, &learning.attribute, path) {
        return Err(TaskRefusal::PathAlreadyHasSkipRule {
            path: path.to_owned(),
        }
        .into());
    }
    if !set_path_rule(&db.web_db, learning.id, path, body.rule).await? {
        return Err(TaskRefusal::TooManyStoredPaths {
            maximum: MAX_PATH_ROWS_PER_ATTRIBUTE,
        }
        .into());
    }

    audit
        .write(
            Action::TaskUpdate,
            EventOwner::task(task.project, task.id),
            changed_fields([("attribute_rules", true)]),
        )
        .await;
    Ok(ok_json("Attribute rule saved".to_string()))
}

fn has_own_rule(task: &MTask, attribute: &str, path: &str) -> bool {
    task.skip_path_rules
        .0
        .iter()
        .any(|rule| rule.path == path && applies_to_attribute(rule, attribute))
}

async fn load_learning_for_task<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    id: AttributeBuildLearningId,
) -> WebResult<MAttributeBuildLearning> {
    by_id::<EAttributeBuildLearning, _>(db, id)
        .await?
        .filter(|learning| {
            learning.project == task.project
                && repository_key_with_flake_dir(&task.repository).as_ref()
                    == Some(&learning.repository)
                && attribute_matches_auto_learn_wildcards(task, &learning.attribute)
        })
        .or_not_found(Resource::Attribute)
}

fn learning_to_response(
    learning: MAttributeBuildLearning,
    skippable_target_failures: i32,
) -> AttributeRulesResponse {
    AttributeRulesResponse {
        id: learning.id,
        branch: branch_key::branch_name(&learning.branch)
            .unwrap_or(&learning.branch)
            .to_owned(),
        latest_is_failure: learning.latest_is_failure,
        gradient_last_counted_at: learning.gradient_last_counted_at,
        skippable_target_failures,
        attribute: learning.attribute,
    }
}

fn path_rules_to_response(
    learned: AttributeLearningWithPaths,
    can_skip: bool,
    task: &MTask,
) -> Vec<PathRule> {
    let AttributeLearningWithPaths { learning, paths } = learned;
    let paths = paths.apply_config_rules_to_attribute(&learning.attribute, &task.skip_path_rules.0);
    let can_skip = can_skip && last_target_build_passed_recently(&learning, now());
    paths
        .rows()
        .map(|row| PathRule {
            path: row.path.clone(),
            rule: row.rule,
            from_task: has_own_rule(task, &learning.attribute, &row.path),
            count_children_separately: row.count_children_separately,
            successful_changes_since_failure: row.successful_changes_since_failure,
            successful_builds_before_skip: successful_builds_before_skip(
                &row.path,
                row.path_build_break_count,
            ),
            skip_build_now: can_skip && paths.changed_file_allows_skip(&row.path),
            path_build_break_count: row.path_build_break_count,
            last_build_failure_time: row.last_build_failure_time,
        })
        .collect()
}
