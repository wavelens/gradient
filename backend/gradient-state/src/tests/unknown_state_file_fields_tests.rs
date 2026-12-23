/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::validate_state_file;
use serde_json::{Value, json};

fn state_json_with_upstream_cache_types() -> Value {
    json!({
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "alice@x.io" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web", "project": "acme", "display_name": "Web",
                "repository": "https://example.com/acme/web.git", "created_by": "alice",
                "triggers": [{ "type": "polling", "config": { "interval_secs": 300 } }]
            }
        },
        "caches": {
            "other": {
                "name": "other", "display_name": "Other", "signing_key_file": "k",
                "public": false, "created_by": "alice"
            },
            "main": {
                "name": "main", "display_name": "Main", "signing_key_file": "k",
                "public": false, "created_by": "alice",
                "projects": [{ "name": "acme", "sign_outputs": null }],
                "upstream_caches": [
                    {
                        "type": "internal", "cache_name": "other", "display_name": null,
                        "url": null, "public_key": null, "http1_only": false,
                        "never_copy_to_cache": false, "active": true
                    },
                    {
                        "type": "external", "display_name": "Example", "cache_name": null,
                        "url": "https://cache.example.org", "public_key": "example:key",
                        "mode": "ReadWrite"
                    }
                ]
            }
        }
    })
}

fn validation_messages(state: &Value) -> Vec<String> {
    let directory = tempfile::TempDir::new().unwrap();
    let file = directory.path().join("state.json");
    std::fs::write(&file, state.to_string()).unwrap();
    let mut messages = validate_state_file(file.to_str().unwrap()).unwrap();
    messages.sort();
    messages
}

#[test]
fn reports_all_unknown_state_fields_with_path() {
    let mut state = state_json_with_upstream_cache_types();
    state["project"] = json!({});
    state["users"]["alice"]["super_user"] = json!(true);
    state["tasks"]["web"]["created_by"] = json!("ghost");
    state["tasks"]["web"]["actions"] = json!([
        { "name": "mail", "type": "send_mail", "events": [], "config": {}, "bogus": 1 }
    ]);
    state["caches"]["main"]["upstream_caches"][1]["bogus"] = json!(1);
    state["api_keys"] = json!({
        "ci": { "name": "ci", "key_file": "k", "owned_by": "alice", "project": "acme" }
    });

    let messages = validation_messages(&state);

    let unknown: Vec<&String> = messages
        .iter()
        .filter(|message| message.ends_with(": Unknown field"))
        .collect();
    assert_eq!(
        unknown,
        [
            "api_keys.ci.project: Unknown field",
            "caches.main.upstream_caches.1.bogus: Unknown field",
            "project: Unknown field",
            "tasks.web.actions.0.bogus: Unknown field",
            "users.alice.super_user: Unknown field",
        ]
    );
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("tasks.web.created_by")),
        "{messages:?}"
    );
}

#[test]
fn unknown_null_fields_are_ignored() {
    let mut state = state_json_with_upstream_cache_types();
    state["users"]["alice"]["super_user"] = Value::Null;
    assert_eq!(validation_messages(&state), Vec::<String>::new());
}
