/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::StorePathMapper;
use sea_orm::prelude::Uuid;
use serde_json::Value;

use crate::redact::Redactor;
use crate::tables::ColumnValueChange;

const KEYS_WITH_WORKER_NAMES: [&str; 3] = [
    "contention_per_worker",
    "measured_relative_build_time_per_worker",
    "timings_by_worker",
];

fn change_for_json_key(parent: &str, key: &str) -> ColumnValueChange {
    match (parent, key) {
        ("devices", "name") => ColumnValueChange::Plain,
        ("bumped_inputs", "name") => ColumnValueChange::Attribute,
        (
            _,
            "architecture"
            | "architectures"
            | "available_architectures"
            | "build_time_prior"
            | "capability"
            | "core_count_reason"
            | "fallbacks"
            | "kind"
            | "queued_at"
            | "ram_need"
            | "ready_at"
            | "reason"
            | "vetoes",
        ) => ColumnValueChange::Plain,
        (_, "required_features" | "system_features") => ColumnValueChange::Feature,
        (_, "pname" | "similar_builds") => ColumnValueChange::Package,
        (_, "drv_path" | "image") => ColumnValueChange::StorePath,
        (_, "depends_on" | "target_inputs") => ColumnValueChange::Attribute,
        (_, "failing_upstream_caches") => ColumnValueChange::Url,
        (_, "labels") => ColumnValueChange::Identity("label"),
        (_, "mounts") => ColumnValueChange::Identity("mount"),
        (_, "secrets") => ColumnValueChange::Identity("secret"),
        (_, "sops_files") => ColumnValueChange::Identity("file"),
        (_, "old_rev" | "new_rev") => ColumnValueChange::Identity("commit"),
        _ => ColumnValueChange::UnknownText,
    }
}

pub(crate) fn rewrite_json_column(
    redactor: &mut Redactor,
    mapper: &StorePathMapper,
    column: &str,
    json: &str,
) -> String {
    match serde_json::from_str::<Value>(json) {
        Ok(mut value) => {
            rewrite_strings_by_json_key(redactor, mapper, "", column, &mut value);
            value.to_string()
        }
        Err(_) => redactor.anonymize_unknown(json),
    }
}

fn rewrite_strings_by_json_key(
    redactor: &mut Redactor,
    mapper: &StorePathMapper,
    parent: &str,
    key: &str,
    value: &mut Value,
) {
    match value {
        Value::String(text) if text.parse::<Uuid>().is_err() => {
            *text =
                change_for_json_key(parent, key).apply(redactor, mapper, key, std::mem::take(text));
        }
        Value::Array(items) => {
            for item in items {
                rewrite_strings_by_json_key(redactor, mapper, parent, key, item);
            }
        }
        Value::Object(fields) => {
            if KEYS_WITH_WORKER_NAMES.contains(&key) {
                *fields = std::mem::take(fields)
                    .into_iter()
                    .map(|(worker, field)| (redactor.identity(&worker, "worker"), field))
                    .collect();
            }
            for (name, field) in fields.iter_mut() {
                rewrite_strings_by_json_key(redactor, mapper, key, name, field);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::tests::redactor;
    use crate::tables::identity_store_path_mapper;
    use serde_json::json;

    fn rewritten(column: &str, value: &Value) -> Value {
        let mut redactor = redactor(true, true);
        let text = rewrite_json_column(
            &mut redactor,
            &identity_store_path_mapper(),
            column,
            &value.to_string(),
        );
        serde_json::from_str(&text).expect("json")
    }

    #[test]
    fn names_of_a_waiting_reason_are_replaced_and_its_cause_stays() {
        let out = rewritten(
            "waiting_reason",
            &json!({
                "kind": "exec_workers",
                "connected_workers": 3,
                "available_architectures": ["x86_64-linux"],
                "unmet": {
                    "architecture": "aarch64-linux",
                    "labels": ["acme-gpu-pool"],
                    "devices": [{"name": "gpu", "count": 1}],
                    "mounts": ["acme-datasets"],
                    "secrets": ["acme-token"],
                    "required_features": ["kvm", "gccarch-znver4", "acme-feature"],
                },
                "failing_upstream_caches": ["https://user:pw@cache.acme.example/x?token=y"],
            }),
        );
        let text = out.to_string();
        assert!(!text.contains("acme"), "{text}");
        assert!(!text.contains("token=y"), "{text}");
        for kept in [
            "exec_workers",
            "aarch64-linux",
            "gpu",
            "kvm",
            "gccarch-znver4",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        assert_eq!(out["connected_workers"], 3);
    }

    #[test]
    fn logins_in_urls_of_unlisted_keys_are_removed_without_any_option() {
        for json in [
            r#"{"added_later": "https://bot:hunter2@cache.example/x"}"#,
            "https://bot:hunter2@cache.example/x {",
        ] {
            let text = rewrite_json_column(
                &mut redactor(false, false),
                &identity_store_path_mapper(),
                "detail",
                json,
            );
            assert!(!text.contains("hunter2"), "{text}");
            assert!(text.contains("cache.example/x"), "{text}");
        }
    }

    #[test]
    fn worker_names_used_as_keys_and_strings_of_unlisted_keys_are_replaced() {
        let id = "0190a5b2-0000-7000-8000-000000000001";
        let out = rewritten(
            "instance_context",
            &json!({
                "contention_per_worker": {"acme-builder": 0.5},
                "output_upload_costs": {"timings_by_worker": {"acme-builder": {"secs_per_mb": 0.1}}},
                "added_later": "acme-value",
                "dispatched_job": id,
            }),
        );
        let text = out.to_string();
        assert!(!text.contains("acme"), "{text}");
        assert_eq!(out["dispatched_job"], id);
        assert_eq!(
            out["contention_per_worker"].as_object().map(|m| m.len()),
            Some(1)
        );
    }

    #[test]
    fn derivation_paths_keep_their_hash_and_text_that_is_not_json_is_replaced() {
        let hash = "2".repeat(32);
        let out = rewritten(
            "job_context",
            &json!({"derivations": [{"drv_path": format!("{hash}-acme-app.drv"), "pname": "acme-app"}]}),
        );
        let path = out["derivations"][0]["drv_path"].as_str().expect("path");
        assert!(path.starts_with(&hash) && path.ends_with(".drv"), "{path}");
        assert!(!out.to_string().contains("acme"), "{out}");

        let mut redactor = redactor(true, true);
        let text = rewrite_json_column(
            &mut redactor,
            &identity_store_path_mapper(),
            "detail",
            "acme {",
        );
        assert!(!text.contains("acme"), "{text}");
    }
}
