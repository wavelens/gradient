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
    AttributeLearningWithPaths, last_target_build_passed_recently, load_learning_rows_with_paths,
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

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/attribute-rules",
    operation_id = "listTaskAttributeRules",
    tag = "tasks",
    summary = "List attribute rules",
    description = "List the attributes a pull request for this task can skip for each target branch, plus the file paths and build results Gradient learned.",
    params(TaskPath),
    responses((status = OK, description = "Attribute rules", body = Vec<AttributeRulesResponse>), WebError)
)]
pub async fn get_task_attribute_rules(
    TaskScope { task, db, .. }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<AttributeRulesResponse>>>> {
    let (Some(repository_key), Ok(may_skip)) = (
        repository_key_with_flake_dir(&task.repository),
        task.may_skip_attributes.join(",").parse::<Wildcard>(),
    ) else {
        return Ok(ok_json(Vec::new()));
    };
    let mut learnings =
        load_target_learning(&db.web_db, task.project, &repository_key, None).await?;
    learnings.retain(|learning| may_skip.matches(&learning.attribute));
    let learned = load_learning_rows_with_paths(&db.web_db, learnings).await?;
    let can_skip = pull_requests_may_skip_attributes(&db.web_db, &task).await?;
    Ok(ok_json(
        learned
            .into_iter()
            .map(|learned| learned_rules_to_response(learned, can_skip, &task))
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
    let learning = by_id::<EAttributeBuildLearning, _>(&db.web_db, body.attribute_build_learning)
        .await?
        .filter(|learning| {
            learning.project == task.project
                && repository_key_with_flake_dir(&task.repository).as_ref()
                    == Some(&learning.repository)
        })
        .or_not_found(Resource::Attribute)?;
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

fn learned_rules_to_response(
    learned: AttributeLearningWithPaths,
    can_skip: bool,
    task: &MTask,
) -> AttributeRulesResponse {
    let AttributeLearningWithPaths { learning, paths } = learned;
    let paths = paths.apply_config_rules_to_attribute(&learning.attribute, &task.skip_path_rules.0);
    let can_skip = can_skip && last_target_build_passed_recently(&learning, now());
    let skip_rules = if task.auto_learn_skip_rules {
        paths.clone()
    } else {
        paths.reset_learned_counts()
    };
    AttributeRulesResponse {
        id: learning.id,
        branch: branch_key::branch_name(&learning.branch)
            .unwrap_or(&learning.branch)
            .to_owned(),
        latest_is_failure: learning.latest_is_failure,
        gradient_last_counted_at: learning.gradient_last_counted_at,
        skippable_target_failures: learning.skippable_target_failures,
        paths: paths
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
                skip_build_now: can_skip && skip_rules.changed_file_allows_skip(&row.path),
                path_build_break_count: row.path_build_break_count,
                last_build_failure_time: row.last_build_failure_time,
            })
            .collect(),
        attribute: learning.attribute,
    }
}
