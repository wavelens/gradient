// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::Client;
use connector::api_keys::ProjectOrCacheOwner;
use connector::git_host_connections::GitHostConnectionSetOwner;
use connector::webhooks::WebhookResource;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers};

const ID: &str = "0191a7c0-0000-7000-8000-000000000001";
const WITHOUT_HTTP_ANSWER: [&str; 9] = [
    "builds::live",
    "evals::live",
    "exec_jobs::attach_program_terminal",
    "exec_jobs::next_event",
    "exec_jobs::open_job_serial_console_socket",
    "exec_jobs::open_port_forward",
    "exec_jobs::resize",
    "exec_jobs::send_bytes",
    "pull_requests::redact_through_agent",
];

static API_DOCUMENT: LazyLock<Value> = LazyLock::new(|| {
    yaml_serde::from_str(include_str!("../../../docs/gradient-api.yaml")).expect("valid YAML")
});

#[derive(Clone)]
struct OpenApiMockResponder {
    with_optional_fields: bool,
    differences: Arc<Mutex<Vec<String>>>,
}

impl Respond for OpenApiMockResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let name = format!("{} {}", request.method, request.url.path());
        let Some(operation) = operation_for_request(request) else {
            self.report(&name, "no such route");
            return ResponseTemplate::new(404);
        };
        self.check_request(&name, operation, request);
        self.sample_answer(operation)
    }
}

impl OpenApiMockResponder {
    fn report(&self, request: &str, difference: &str) {
        self.differences
            .lock()
            .expect("lock")
            .push(format!("{request}: {difference}"));
    }

    fn check_request(&self, name: &str, operation: &Value, request: &Request) {
        let is_public = operation["security"]
            .as_array()
            .is_none_or(|options| options.contains(&json!({})));
        if !is_public && !request.headers.contains_key("authorization") {
            self.report(name, "no Authorization header");
        }

        let sent: BTreeSet<String> = request
            .url
            .query_pairs()
            .map(|(key, _)| key.into_owned())
            .collect();
        let parameters: Vec<&Value> = operation["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .map(resolve)
            .filter(|parameter| parameter["in"] == "query")
            .collect();
        for key in &sent {
            if !parameters
                .iter()
                .any(|parameter| parameter["name"] == *key.as_str())
            {
                self.report(name, &format!("unknown query parameter {key}"));
            }
        }
        for parameter in parameters {
            let key = parameter["name"].as_str().unwrap_or_default();
            if parameter["required"] == true && !sent.contains(key) {
                self.report(name, &format!("no query parameter {key}"));
            }
        }

        let body = resolve(&operation["requestBody"]);
        let schema = &body["content"]["application/json"]["schema"];
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(sent) if !schema.is_null() => {
                let mut differences = Vec::new();
                find_schema_differences(schema, &sent, "body", &mut differences);
                for difference in differences {
                    self.report(name, &difference);
                }
            }
            Ok(_) if body["content"].is_null() => self.report(name, "unexpected body"),
            Err(_) if body["required"] == true && request.body.is_empty() => {
                self.report(name, "no body");
            }
            _ => {}
        }
    }

    fn sample_answer(&self, operation: &Value) -> ResponseTemplate {
        let (status, answer) = operation["responses"]
            .as_object()
            .into_iter()
            .flatten()
            .find(|(status, _)| status.starts_with('2'))
            .expect("a success answer");
        let template = ResponseTemplate::new(status.parse::<u16>().expect("a status"));
        let Some((kind, content)) = resolve(answer)["content"]
            .as_object()
            .and_then(|content| content.iter().next())
        else {
            return template;
        };
        let sample = sample_json_for_schema(&content["schema"], self.with_optional_fields, 0);
        match (kind.as_str(), sample) {
            ("application/json" | "application/x-ndjson", sample) => {
                template.set_body_raw(format!("{sample}\n"), kind)
            }
            (_, Value::String(text)) => template.set_body_raw(text, kind),
            _ => template.set_body_raw("a", kind),
        }
    }
}

fn operation_for_request(request: &Request) -> Option<&'static Value> {
    let sent: Vec<&str> = request.url.path().split('/').collect();
    API_DOCUMENT["paths"]
        .as_object()?
        .iter()
        .filter_map(|(template, operations)| {
            let parts: Vec<&str> = template.split('/').collect();
            let operation = operations.get(request.method.as_str().to_lowercase())?;
            let fits = parts.len() == sent.len()
                && parts
                    .iter()
                    .zip(&sent)
                    .all(|(part, sent)| part.starts_with('{') || part == sent);
            let variables = parts.iter().filter(|part| part.starts_with('{')).count();
            fits.then_some((variables, operation))
        })
        .min_by_key(|(variables, _)| *variables)
        .map(|(_, operation)| operation)
}

fn resolve(schema: &Value) -> &Value {
    match schema["$ref"].as_str() {
        Some(reference) => {
            let found = API_DOCUMENT.pointer(reference.trim_start_matches('#'));
            resolve(found.expect("a known reference"))
        }
        None => schema,
    }
}

fn allows(schema: &Value, kind: &str) -> bool {
    match &schema["type"] {
        Value::String(only) => only == kind,
        Value::Array(kinds) => kinds.iter().any(|one| one == kind),
        _ => false,
    }
}

fn alternatives(schema: &Value) -> Option<&Vec<Value>> {
    schema["oneOf"]
        .as_array()
        .or_else(|| schema["anyOf"].as_array())
}

fn sample_json_for_schema(schema: &Value, with_optional_fields: bool, depth: usize) -> Value {
    let sample = |schema: &Value| sample_json_for_schema(schema, with_optional_fields, depth + 1);
    let schema = resolve(schema);

    if let Some(parts) = schema["allOf"].as_array() {
        let fields = parts.iter().filter_map(|part| match sample(part) {
            Value::Object(fields) => Some(fields),
            _ => None,
        });
        return Value::Object(fields.flatten().collect());
    }
    if let Some(choices) = alternatives(schema) {
        let null = choices.iter().find(|choice| allows(choice, "null"));
        let value = choices.iter().find(|choice| !allows(choice, "null"));
        let choice = if with_optional_fields {
            value.or(null)
        } else {
            null.or(value)
        };
        return sample(choice.expect("a choice"));
    }
    if let Some(value) = schema["enum"].get(0).or_else(|| schema.get("const")) {
        return value.clone();
    }
    if allows(schema, "null") && !(with_optional_fields && schema["type"].is_array()) {
        return Value::Null;
    }
    if allows(schema, "boolean") {
        return json!(false);
    }
    if allows(schema, "integer") {
        return json!(schema["minimum"].as_u64().unwrap_or(1).max(1));
    }
    if allows(schema, "number") {
        return json!(1.5);
    }
    if allows(schema, "string") {
        return json!(match schema["format"].as_str() {
            Some("uuid") => ID,
            Some("date-time" | "date-time-local") => "2026-01-01T00:00:00",
            Some("date") => "2026-01-01",
            Some("uri") => "https://example.com/",
            _ => "a",
        });
    }
    if allows(schema, "array") {
        let item = resolve(&schema["items"]);
        if depth > 12 {
            return json!([]);
        }
        return match alternatives(item).or_else(|| item["enum"].as_array()) {
            Some(choices) if item["enum"].is_null() => choices.iter().map(sample).collect(),
            Some(values) => json!(values),
            None => json!([sample(item)]),
        };
    }

    let required = schema["required"].as_array();
    let fields = schema["properties"].as_object().into_iter().flatten();
    Value::Object(
        fields
            .filter(|(name, _)| {
                with_optional_fields
                    || required.is_some_and(|required| required.iter().any(|r| r == name.as_str()))
            })
            .map(|(name, field)| (name.clone(), sample(field)))
            .collect::<Map<_, _>>(),
    )
}

fn find_schema_differences(schema: &Value, value: &Value, path: &str, found: &mut Vec<String>) {
    let schema = resolve(schema);
    if let Some(choices) = alternatives(schema) {
        let attempts: Vec<Vec<String>> = choices
            .iter()
            .map(|choice| {
                let mut differences = Vec::new();
                find_schema_differences(choice, value, path, &mut differences);
                differences
            })
            .collect();
        found.extend(
            attempts
                .into_iter()
                .min_by_key(Vec::len)
                .unwrap_or_default(),
        );
        return;
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|values| !values.contains(value))
    {
        found.push(format!("{path} is {value}"));
    }

    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let is_float = value.is_number() && allows(schema, "number");
    if !schema["type"].is_null() && !allows(schema, kind) && !is_float {
        found.push(format!("{path} is {kind}, not {}", schema["type"]));
    }

    match value {
        Value::Array(items) => {
            for item in items {
                find_schema_differences(&schema["items"], item, &format!("{path}[]"), found);
            }
        }
        Value::Object(fields) if schema["properties"].is_object() => {
            for (name, field) in fields {
                match schema["properties"].get(name) {
                    Some(schema) => {
                        find_schema_differences(schema, field, &format!("{path}.{name}"), found);
                    }
                    None if !schema["additionalProperties"].is_object() => {
                        found.push(format!("{path}.{name} is unknown"));
                    }
                    None => {}
                }
            }
            for name in schema["required"].as_array().into_iter().flatten() {
                if !fields.contains_key(name.as_str().unwrap_or_default()) {
                    found.push(format!("{path}.{name} is missing"));
                }
            }
        }
        _ => {}
    }
}

fn body_from_schema<T: DeserializeOwned>() -> T {
    let name = std::any::type_name::<T>()
        .rsplit("::")
        .next()
        .expect("a type name");
    let sample = sample_json_for_schema(&API_DOCUMENT["components"]["schemas"][name], true, 0);
    serde_json::from_value(sample).unwrap_or_else(|e| panic!("sample of {name}: {e}"))
}

async fn start_api(with_optional_fields: bool) -> (MockServer, Client, OpenApiMockResponder) {
    let responder = OpenApiMockResponder {
        with_optional_fields,
        differences: Arc::default(),
    };
    let server = MockServer::start().await;
    Mock::given(matchers::any())
        .respond_with(responder.clone())
        .mount(&server)
        .await;
    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .expect("a client");
    (server, client, responder)
}

macro_rules! record_call_errors {
    ($calls:ident, $module:literal, $api:expr; $($name:ident($($argument:expr),*)),+ $(,)?) => {
        $(
            let error = $api.$name($($argument),*).await.err();
            $calls.push((
                concat!($module, "::", stringify!($name)),
                error.map(|error| error.to_string()),
            ));
        )+
    };
}

async fn call_every_function(client: &Client) -> Vec<(&'static str, Option<String>)> {
    use body_from_schema as body;
    let mut calls = Vec::new();

    record_call_errors!(calls, "lib", client; health());
    record_call_errors!(calls, "admin", client.admin();
        workers(),
        get_registered_worker_by_id(ID),
        set_worker_draining_enabled(ID, true),
        get_admin_config_options_with_values_and_sources(),
        get_admin_storage_disk_usage_and_gc_stats(),
        request_gc_round(),
        export_state_configuration_as_text("nix"),
        set_draining_enabled(true),
        request_deep_gc_round(),
        list_admin_background_tasks(),
        get_admin_task_by_id(ID),
    );
    for owner in [
        ProjectOrCacheOwner::Project("p".into()),
        ProjectOrCacheOwner::Cache("c".into()),
    ] {
        record_call_errors!(calls, "api_keys", client.owned_api_keys();
            list(&owner),
            create(&owner, body()),
            edit(&owner, ID, body()),
            revoke(&owner, ID),
            regenerate(&owner, ID),
            delete(&owner, ID),
        );
    }
    record_call_errors!(calls, "auth", client.auth();
        register(body()),
        basic_login(body()),
        renew_session(),
        cli_device_start(),
        cli_device_poll(body()),
        logout(),
    );
    record_call_errors!(calls, "build_requests", client.build_requests();
        upload_source_chunk(ID, ID, 0, "a".into()),
        finalize_source(ID, ID, body()),
    );
    record_call_errors!(calls, "builds", client.builds();
        get(ID),
        get_build_log_without_color_codes(ID, Some(1)),
        log_stream(ID, |_| {}),
        log_lines(ID, 1, Some(2), Some(1)),
        log_search(ID, "a", true, Some(1)),
        graph(ID),
        retry(ID),
        abort(ID),
        prioritize(ID),
        closure(ID),
        runtime_closure(ID),
        sbom(ID, true),
        download_file(ID, "f"),
    );
    record_call_errors!(calls, "caches", client.caches();
        list(),
        create(body()),
        get("c"),
        update("c", body()),
        delete("c"),
        public_key("c"),
        rotate_cache_signing_key("c"),
        upstream_caches("c"),
        add_upstream_cache("c", body()),
        update_upstream_cache("c", ID, body()),
        delete_upstream_cache("c", ID),
        test_upstream_cache("c", ID),
        activate_cache("c"),
        deactivate_cache("c"),
        make_cache_public("c"),
        make_cache_private("c"),
        list_members("c"),
        invite_cache_member("c", body()),
        update_cache_member_role("c", body()),
        delete_cache_member("c", body()),
        list_pending_invitations("c"),
        revoke_pending_invitation("c", body()),
        list_roles_and_available_permissions("c"),
        fetch_cache_role("c", ID),
        create_custom_role("c", body()),
        update_custom_role("c", ID, body()),
        delete_custom_role("c", ID),
        list_teams_granted_access_to_cache("c"),
        grant_team_access_to_cache("c", body()),
        update_cache_team_grant_role("c", "t", body()),
        remove_team_grant("c", "t"),
        list_projects_subscribed_to_cache("c"),
        list_subscription_requests("c"),
        approve_subscription_request("c", "p"),
        deny_subscription_request("c", "p"),
        nars_list("c", connector::caches::NarListQuery {
            hash: Some("a".into()),
            package: Some("a".into()),
            sort: Some("a".into()),
            order: Some("a".into()),
            pinned: Some(true),
            page: Some(1),
            per_page: Some(1),
        }),
        nar_show("c", "h"),
        nar_pin("c", "h", true),
        nar_unpin_with_include_referenced_paths("c", "h", true),
        nars_stats("c"),
        find_missing_nars("c", &["h".into()]),
        nar_upload_with_narinfo("c", &body(), "a".into()),
        nar_upload_chunk("c", "h", Some(uuid::Uuid::nil()), 0, "a".into()),
        nar_upload_verify("c", "h", uuid::Uuid::nil(), &body()),
        nar_upload_finalize("c", "h", Some(uuid::Uuid::nil()), &body()),
        nar_delete("c", "h"),
    );
    record_call_errors!(calls, "commits", client.commits(); get(ID));
    record_call_errors!(calls, "evals", client.evals();
        get(ID),
        abort(ID, true),
        builds(ID),
        stream_builds(ID, |_| {}),
        messages(ID),
        artefacts(ID),
        retry(ID),
        prioritize(ID),
        summary(ID),
        report(ID, &connector::evals::EvaluationReportQueryParameters {
            anonymize_identities: true,
            anonymize_packages: true,
            include_logs: true,
            include_instance: true,
            include_exec: true,
        }),
        closure(ID),
        runtime_closure(ID),
        flake_graph(ID),
    );
    record_call_errors!(calls, "exec_jobs", client.exec_jobs();
        of_evaluation(ID),
        get(ID),
        log(ID, 1),
        abort(ID, true),
        list_output_files(ID, Some(1)),
        download_job_output_file_from_node(ID, "f", Some(1)),
        set_vm_keep_running(ID, true),
        set_comment(ID, "text".into()),
        get_exec_job_pull_requests(ID),
    );
    record_call_errors!(calls, "flake_inputs", client.flake_inputs();
        list("p", "t"),
        create("p", "t", &body()),
        get("p", "t", ID),
        update("p", "t", ID, Some("i"), Some(Some("u"))),
        delete("p", "t", ID),
    );
    for owner in [
        GitHostConnectionSetOwner::Instance,
        GitHostConnectionSetOwner::Project("p".into()),
        GitHostConnectionSetOwner::Team("t".into()),
    ] {
        record_call_errors!(calls, "git_host_connections", client.git_host_connections();
            list(&owner),
            create(&owner, &body()),
            get(&owner, ID),
            update(&owner, ID, &body()),
            delete(&owner, ID),
            check(&owner, ID),
            list_tasks(&owner, ID),
            list_latest_webhook_deliveries_for_git_host_connection(&owner, ID),
        );
        if matches!(owner, GitHostConnectionSetOwner::Project(_)) {
            continue;
        }
        record_call_errors!(calls, "git_host_connections", client.git_host_connections();
            list_repository_grants_for_git_host_connection(&owner, ID),
            create_repository_grant(&owner, ID, &body()),
            delete_repository_grant(&owner, ID, &serde_json::from_value(json!(ID)).expect("an id")),
        );
    }
    record_call_errors!(calls, "projects", client.projects();
        list(),
        create(body()),
        get("p"),
        update("p", body()),
        delete("p", Some(1)),
        users("p"),
        list_project_access("p"),
        add_user("p", body()),
        remove_user("p", body()),
        ssh_key("p"),
        regenerate_ssh("p"),
        login_ssh_keys("p"),
        add_login_ssh_key("p", body()),
        delete_login_ssh_key("p", ID),
        subscriptions("p"),
        subscribe("p", "c", body()),
        get_project_readiness("p"),
        unsubscribe("p", "c"),
        list_secret_summaries("p"),
        get_project_secret_summary("p", "s"),
        put_project_secret("p", "s", body()),
        delete_project_secret("p", "s"),
        list_project_nix_channels("p"),
        add_project_nix_channel("p", body()),
        update_project_nix_channel_url("p", "n", body()),
        delete_project_nix_channel("p", "n"),
        list_project_task_repositories("p"),
        add_project_git_repository("p", body()),
        set_git_repo_host_connection("p", ID, body()),
        delete_project_git_repo("p", ID),
        sync_tasks("p", ID),
        get_project_sops_recipient("p"),
        make_project_public("p"),
        make_project_private("p"),
        list_project_team_grants("p"),
        grant_team_access_to_project("p", body()),
        update_project_team_grant("p", "t", body()),
        remove_project_team_grant("p", "t"),
        list_pending_project_invitations("p"),
        revoke_project_invitation("p", body()),
    );
    record_call_errors!(calls, "pull_requests", client.pull_requests(); open("p", "t", body()));
    record_call_errors!(calls, "sbom", client.sbom();
        list_task_products("p", "t"),
        list_older_releases(ID, Some(ID)),
        create_release("p", "t", &body()),
        get_release_summary(ID),
        get_release_sbom(ID),
        download_draft_sbom(ID, "cyclonedx"),
        publish_release(ID, &body()),
        list_published_documents(ID),
        download_published_sbom(ID, 1, "spdx"),
        download_published_signature(ID, 1, "spdx"),
    );
    record_call_errors!(calls, "search", client.search(); find_by_query("a", Some(1)));
    record_call_errors!(calls, "task_event_actions", client.task_event_actions();
        list("p", "t"),
        create("p", "t", &body()),
        get("p", "t", ID),
        update("p", "t", ID, &body()),
        delete("p", "t", ID),
        list_delivery_history("p", "t", ID, Some(1), Some(1)),
        get_task_action_delivery_with_bodies("p", "t", ID, ID),
        test("p", "t", ID),
    );
    let connection = serde_json::from_value(json!(ID)).expect("an id");
    record_call_errors!(calls, "task_repository", client.task_repository();
        get("p", "t"),
        set_task_repository_git_host_connection_and_commit_status_reporting(
            "p", "t", Some(Some(&connection)), Some(true)
        ),
        post_pending_test_commit_status_to_last_evaluated_commit("p", "t"),
        add_project_ssh_public_key_as_read_only_deploy_key("p", "t"),
        create_repository_webhook("p", "t"),
    );
    record_call_errors!(calls, "tasks", client.tasks();
        list("p"),
        get("p", "t"),
        create("p", body()),
        duplicate_task("p", "t", &body()),
        get_webhook_trigger_suggestions_for_repository("p", "r"),
        update("p", "t", body()),
        delete("p", "t", Some(1)),
        details("p", "t"),
        channel("p", "t"),
        entry_points("p", "t", Some(ID), Some(1), Some(1)),
        evaluate("p", "t", Some("a")),
        evaluations("p", "t"),
        list_task_evaluations_at_commit("p", "t", "a"),
        list_release_ready_task_evaluations_at_commit("p", "t", "a"),
        triggers("p", "t"),
        create_trigger("p", "t", body()),
        get_trigger("p", "t", ID),
        update_trigger("p", "t", ID, body()),
        delete_trigger("p", "t", ID),
        move_task_to_project("p", "t", "q"),
        set_default_trigger("p", "t", ID),
        replace_trigger_secret("p", "t", ID),
        test_trigger("p", "t", ID),
    );
    record_call_errors!(calls, "teams", client.teams();
        list(),
        create(body()),
        get("t"),
        update("t", body()),
        delete("t"),
        list_members("t"),
        add_user("t", body()),
        update_team_member_role("t", body()),
        remove_team_member("t", body()),
        list_pending_invitations("t"),
        withdraw_team_invitation("t", body()),
        list_team_grant_requests("t"),
        approve_grant_request("t", ID),
        reject_team_grant_request("t", ID),
        list_projects_and_caches_granting_team("t"),
        list_team_workers("t"),
        register_team_worker("t", body()),
        update_team_worker("t", ID, body()),
        delete_team_worker("t", ID),
        get_team_workers_demand_missing_capabilities("t", Some("p")),
    );
    record_call_errors!(calls, "user", client.user();
        get_own_access_summary(),
        get_user_access_summary("u"),
        delete_own_account(body()),
        get_user_settings(),
        keys(),
        create_key(body()),
        edit_api_key(ID, body()),
        delete_api_key_by_name("k"),
        key_permissions(),
        revoke_key(ID),
        get_ssh_keys(),
        add_user_ssh_key(body()),
        delete_user_ssh_key(ID),
        list_sessions(Some(1), Some(1)),
        delete_session(ID),
        list_requests_awaiting_my_decision(),
        accept_user_invite("i"),
        decline_user_invite("i"),
        disconnect_user_linked_login_provider("github"),
        get(),
    );
    for owner in [
        WebhookResource::Project("p".into()),
        WebhookResource::Team("t".into()),
        WebhookResource::Cache("c".into()),
        WebhookResource::Instance,
    ] {
        record_call_errors!(calls, "webhooks", client.webhooks();
            list(&owner),
            create(&owner, body()),
            get(&owner, ID),
            update(&owner, ID, body()),
            delete(&owner, ID),
            list_webhook_delivery_attempts(&owner, ID, Some(1), Some(1)),
            get_webhook_delivery_attempt(&owner, ID, ID),
            rotate_webhook_signing_secret(&owner, ID),
            send_webhook_test_ping(&owner, ID),
        );
    }
    record_call_errors!(calls, "workers", client.workers();
        list("p"),
        create("p", body()),
        update("p", ID, body()),
        get_worker_metrics("p", ID),
        test_worker_connection_and_authorization("p", ID),
        delete("p", ID),
    );
    calls
}

#[tokio::test]
async fn client_matches_api_document() {
    for with_optional_fields in [true, false] {
        let (_server, client, responder) = start_api(with_optional_fields).await;
        let mut problems: Vec<String> = call_every_function(&client)
            .await
            .into_iter()
            .filter(|(name, _)| with_optional_fields || *name != "user::get")
            .filter_map(|(name, error)| Some(format!("{name}: {}", error?)))
            .collect();
        problems.append(&mut responder.differences.lock().unwrap());
        assert!(
            problems.is_empty(),
            "with optional fields: {with_optional_fields}\n{}",
            problems.join("\n")
        );
    }
}

#[tokio::test]
async fn all_public_async_functions_called() {
    let (_server, client, _) = start_api(true).await;
    let called: BTreeSet<String> = call_every_function(&client)
        .await
        .into_iter()
        .map(|(name, _)| name.to_owned())
        .chain(WITHOUT_HTTP_ANSWER.map(str::to_owned))
        .collect();

    let mut declared = BTreeSet::new();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let path = entry.unwrap().path();
        let module = path.file_stem().unwrap().to_string_lossy().into_owned();
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            if let Some(function) = line.trim_start().strip_prefix("pub async fn ") {
                let name = function.split(['(', '<']).next().unwrap_or_default();
                declared.insert(format!("{module}::{name}"));
            }
        }
    }
    declared.remove("task_evaluation_build_reference_parser::get_evaluation_uuid");
    assert_eq!(called, declared);
}
