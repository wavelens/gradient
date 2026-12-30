/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::endpoints::badges::BadgeStyle;
use crate::endpoints::board_cache::BoardCacheSnapshot;
use crate::endpoints::builds::graph::GraphDirection;
use crate::endpoints::releases::published::PublishedSbomFile;
use crate::endpoints::releases::sbom::SbomFormat;
use crate::endpoints::stats::TrafficKind;
use crate::error::{ErrorResponseBody, WebError};
use crate::routes::{self, BodyLimits};
use crate::scim::ScimErrorBody;
use axum::extract::DefaultBodyLimit;
use gradient_types::{ApiId, ProjectGitRepositoryId, PullRequestApprovalId, SessionId, SshKeyId};
use std::collections::{BTreeMap, BTreeSet};
use utoipa::openapi::path::{Operation, PathItem};
use utoipa::openapi::response::{Response, ResponseBuilder};
use utoipa::openapi::schema::{
    AdditionalProperties, ArrayItems, KnownFormat, ObjectBuilder, Schema, SchemaFormat, Type, empty,
};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme};
use utoipa::openapi::{Content, OpenApi as Spec, Ref, RefOr};
use utoipa::{IntoParams, IntoResponses, Modify, OpenApi, PartialSchema, ToSchema};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};

pub const BEARER: &str = "bearerAuth";
pub const CACHE_BASIC: &str = "cacheBasic";
pub const METRICS: &str = "metricsAuth";
pub const SCIM: &str = "scimBearer";
const ERROR_RESPONSE: &str = "Error";
const JSON: &str = "application/json";
#[derive(OpenApi)]
#[openapi(
    info(title = "Gradient API", description = include_str!("api.md")),
    components(schemas(ErrorResponseBody, ScimErrorBody, ApiId, SessionId, BadgeStyle, TrafficKind, BoardCacheSnapshot, GraphDirection, SbomFormat, PublishedSbomFile)),
    tags(
        (name = "general", description = "Health check and server configuration"),
        (name = "board", description = "Job Board - metric queries, live assigned jobs, workers, scoring, and expensive builds"),
        (name = "webhooks", description = "Project, cache and instance webhooks for durable events"),
        (name = "notices", description = "Notices at the top of the dashboard, project pages and cache pages, shown within an optional time window"),
        (name = "auth", description = "Authentication - login, register, OAuth/OIDC"),
        (name = "user", description = "Current user profile, API keys, and settings"),
        (name = "dashboard", description = "Personal dashboard - the viewer's task table, stat tiles and activity heatmap"),
        (name = "projects", description = "Project management, members, SSH keys, cache subscriptions"),
        (name = "teams", description = "Teams, their members, workers, grants and requests"),
        (name = "tasks", description = "Task management and evaluation triggers"),
        (name = "releases", description = "Products of a task, their releases and SBOM states"),
        (name = "triggers", description = "Per-task evaluation triggers (polling, reporter_push, reporter_pull_request, time)"),
        (name = "flake-inputs", description = "Per-task flake input URL overrides applied during evaluation fetch."),
        (name = "evals", description = "Evaluation details, status, and log streaming"),
        (name = "builds", description = "Build details, logs, artefact downloads, and dependency graph"),
        (name = "exec-jobs", description = "Exec jobs - status, wait reason, attempts, phases, logs, abort and run again"),
        (name = "build-requests", description = "Ad-hoc build requests from `gradient build` - CLI-uploaded source evaluated under a per-project build-request task. Flake inputs served over `git+ssh://` are fetched using the project's SSH key, and `input_overrides` can override remote flake inputs for the run."),
        (name = "workers", description = "Worker registration and live status (proto workers connected via WebSocket)"),
        (name = "caches", description = "Binary cache management"),
        (name = "nix-cache", description = "Nix binary cache protocol, served at the server root"),
        (name = "nix-channel", description = "Nix channels published by channel tasks, served at the server root"),
        (name = "commits", description = "Commit records"),
        (name = "actions", description = "Per-task Actions (Send Mail, Send Web Request, Git Host Status Report)"),
        (name = "git-host-webhooks", description = "Incoming Git host webhooks (external Git hosts -> Gradient push triggers)"),
        (name = "git-host-connections", description = "Connections to Git hosts belong to a project, a team, or an instance. Tasks select one of those connections to receive webhook events and report commit status."),
        (name = "admin", description = "Server-wide administrative endpoints. All routes require the caller to have the `superuser` flag."),
        (name = "scim", description = "SCIM 2.0 instance-level provisioning (Users + Groups), bearer-token authenticated, mounted at `/scim/v2` only when SCIM is enabled.")
    ),
    modifiers(&SharedComponents)
)]
struct ApiDoc;

struct SharedComponents;

impl Modify for SharedComponents {
    fn modify(&self, spec: &mut Spec) {
        let components = spec.components.get_or_insert_default();
        components.add_security_scheme(
            BEARER,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer).bearer_format("JWT")
                    .description(Some("JWT obtained from `/auth/basic/login`, or an API key prefixed with `GRAD`\n(e.g. `Bearer GRADabcdef...`)."))
                    .build(),
            ),
        );
        components.add_security_scheme(
            CACHE_BASIC,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Basic)
                    .description(Some(
                        "Any username; a JWT or an API key as the password. Private caches only.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            METRICS,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some("Operator-configured bearer token loaded from `GRADIENT_METRICS_TOKEN_FILE`.\nIndependent of user authentication."))
                    .build(),
            ),
        );
        components.add_security_scheme(
            SCIM,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some("Operator-configured SCIM provisioning token loaded from\n`GRADIENT_SCIM_TOKEN_FILE`. Presented by the IdP (Okta/Entra) on every\n`/scim/v2` request. Independent of user authentication."))
                    .build(),
            ),
        );
        components
            .responses
            .insert(ERROR_RESPONSE.to_string(), RefOr::T(error_response()));
    }
}

fn error_response() -> Response {
    ResponseBuilder::new()
        .description("Refused or failed request, with the reason in `code` and `message`")
        .content(
            JSON,
            Content::new(Some(Ref::from_schema_name(ErrorResponseBody::name()))),
        )
        .build()
}

impl IntoResponses for WebError {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        BTreeMap::from([(
            "default".to_string(),
            RefOr::Ref(Ref::from_response_name(ERROR_RESPONSE)),
        )])
    }
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectPath {
    pub project: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectSecretPath {
    pub project: String,
    pub name: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct CustomLicensePath {
    pub project: String,
    pub id: gradient_types::CustomLicenseId,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct LockFileReaderPath {
    pub project: String,
    pub id: gradient_types::LockFileParserId,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct FilePatternPath {
    pub project: String,
    pub pattern: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct NixChannelPath {
    pub project: String,
    pub name: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectRepositoryPath {
    pub project: String,
    pub repository: ProjectGitRepositoryId,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectSshHostKeyPathParameters {
    pub project: String,
    pub host_key: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectSshKeyPathParameters {
    pub project: String,
    pub ssh_key: SshKeyId,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ProjectGitHttpsCredentialPathParameters {
    pub project: String,
    pub credential: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct TaskPath {
    pub project: String,
    pub task: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct ApprovalPath {
    pub project: String,
    pub task: String,
    pub approval: PullRequestApprovalId,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct CachePath {
    pub cache: String,
}

#[derive(IntoParams)]
#[into_params(parameter_in = Path)]
pub struct TeamPath {
    pub team: String,
}

pub(crate) fn operations_mut(spec: &mut Spec) -> impl Iterator<Item = &mut Operation> {
    spec.paths
        .paths
        .values_mut()
        .flat_map(|item: &mut PathItem| {
            [
                &mut item.get,
                &mut item.put,
                &mut item.post,
                &mut item.delete,
                &mut item.patch,
                &mut item.head,
                &mut item.options,
                &mut item.trace,
            ]
            .into_iter()
            .flatten()
        })
}

pub(crate) fn enveloped<S>(mut router: OpenApiRouter<S>) -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    for operation in operations_mut(router.get_openapi_mut()) {
        for response in operation.responses.responses.values_mut() {
            let RefOr::T(response) = response else {
                continue;
            };
            if let Some(RefOr::T(content)) = response.content.get_mut(JSON) {
                content.schema = Some(envelope(content.schema.take()));
            }
        }
    }
    router
}

fn envelope(message: Option<RefOr<Schema>>) -> RefOr<Schema> {
    ObjectBuilder::new()
        .property("error", bool::schema())
        .required("error")
        .property("message", message.unwrap_or_else(|| empty().into()))
        .required("message")
        .into()
}

pub(crate) fn secured<S>(mut router: OpenApiRouter<S>, scheme: &str) -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    for operation in operations_mut(router.get_openapi_mut()) {
        operation.security = Some(vec![SecurityRequirement::new(scheme, [] as [&str; 0])]);
    }
    router
}

pub struct Binary;

impl PartialSchema for Binary {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::Binary)))
            .into()
    }
}

impl ToSchema for Binary {}

pub(crate) fn optionally_secured<S>(mut router: OpenApiRouter<S>, scheme: &str) -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    for operation in operations_mut(router.get_openapi_mut()) {
        operation.security = Some(vec![
            SecurityRequirement::default(),
            SecurityRequirement::new(scheme, [] as [&str; 0]),
        ]);
    }
    router
}

pub(crate) fn unsecured<S>(mut router: OpenApiRouter<S>) -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    for operation in operations_mut(router.get_openapi_mut()) {
        operation.security = Some(Vec::new());
    }
    router
}

pub(crate) fn limited<S>(
    (schemas, paths, method_router): UtoipaMethodRouter<S>,
    limit: usize,
) -> UtoipaMethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    (
        schemas,
        paths,
        method_router.layer(DefaultBodyLimit::max(limit)),
    )
}

pub(crate) fn wildcard<S>(
    mut router: OpenApiRouter<S>,
    (schemas, paths, method_router): UtoipaMethodRouter<S>,
) -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    let route: Vec<String> = paths.paths.keys().map(|path| wildcard_path(path)).collect();
    let spec = router.get_openapi_mut();
    spec.paths.merge(paths);
    spec.components
        .get_or_insert_default()
        .schemas
        .extend(schemas);
    route.iter().fold(router, |router, path| {
        router.route(path, method_router.clone())
    })
}

fn wildcard_path(documented: &str) -> String {
    match documented.rfind('{') {
        Some(open) => format!("{}{{*{}", &documented[..open], &documented[open + 1..]),
        None => documented.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("operation id `{0}` names more than a single operation")]
    RepeatedOperationId(String),
    #[error("operation without an operation id")]
    MissingOperationId,
    #[error("change the schemas: {0}")]
    Schemas(#[from] serde_json::Error),
    #[error("write the spec as YAML: {0}")]
    Yaml(String),
}

fn collect_reachable_schema_names(
    value: &serde_json::Value,
    schemas: &serde_json::Value,
    names: &mut BTreeSet<String>,
) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, field) in fields {
                let name = field
                    .as_str()
                    .filter(|_| key == "$ref")
                    .and_then(|path| path.strip_prefix("#/components/schemas/"));
                match name {
                    Some(name) if names.insert(name.to_owned()) => {
                        collect_reachable_schema_names(&schemas[name], schemas, names);
                    }
                    _ => collect_reachable_schema_names(field, schemas, names),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_reachable_schema_names(item, schemas, names);
            }
        }
        _ => {}
    }
}

fn forbid_unknown_request_fields(spec: &mut Spec) -> Result<(), SpecError> {
    let Some(mut components) = spec.components.take() else {
        return Ok(());
    };
    let schemas = serde_json::to_value(&components.schemas)?;
    let mut in_requests = BTreeSet::new();
    let mut in_responses = BTreeSet::new();
    for operation in operations_mut(spec) {
        if operation.tags.iter().flatten().any(|tag| tag == "scim") {
            continue;
        }
        let request = serde_json::to_value(&operation.request_body)?;
        let responses = serde_json::to_value(&operation.responses)?;
        collect_reachable_schema_names(&request, &schemas, &mut in_requests);
        collect_reachable_schema_names(&responses, &schemas, &mut in_responses);
    }

    for name in in_requests.difference(&in_responses) {
        if let Some(RefOr::T(Schema::Object(object))) = components.schemas.get_mut(name)
            && !object.properties.is_empty()
        {
            object
                .additional_properties
                .get_or_insert_with(|| Box::new(AdditionalProperties::FreeForm(false)));
        }
    }
    spec.components = Some(components);
    Ok(())
}

fn set_time_fields_to_date_time_local(schema: &mut RefOr<Schema>) {
    let RefOr::T(schema) = schema else {
        return;
    };
    match schema {
        Schema::Object(object) => {
            if let Some(SchemaFormat::KnownFormat(KnownFormat::DateTime)) = object.format {
                object.format = Some(SchemaFormat::Custom("date-time-local".to_owned()));
            }
            object
                .properties
                .values_mut()
                .for_each(set_time_fields_to_date_time_local);
            if let Some(AdditionalProperties::RefOr(values)) =
                object.additional_properties.as_deref_mut()
            {
                set_time_fields_to_date_time_local(values);
            }
        }
        Schema::Array(array) => {
            if let ArrayItems::RefOrSchema(items) = &mut array.items {
                set_time_fields_to_date_time_local(items);
            }
        }
        Schema::OneOf(one_of) => one_of
            .items
            .iter_mut()
            .for_each(set_time_fields_to_date_time_local),
        Schema::AllOf(all_of) => all_of
            .items
            .iter_mut()
            .for_each(set_time_fields_to_date_time_local),
        Schema::AnyOf(any_of) => any_of
            .items
            .iter_mut()
            .for_each(set_time_fields_to_date_time_local),
        _ => {}
    }
}

pub fn api_spec() -> Result<Spec, SpecError> {
    let limits = BodyLimits::for_spec();
    let api = OpenApiRouter::new()
        .merge(routes::auth_api(&limits))
        .merge(routes::account_api())
        .merge(routes::browser_session_account_api())
        .merge(routes::optional_api())
        .merge(routes::optional_sign_in_read_routes())
        .merge(routes::required_signin_action_api_routes())
        .merge(routes::router_of_routes_accepting_token_query_credential())
        .merge(routes::auth_sensitive())
        .merge(routes::provider_callback_routes())
        .merge(routes::cli_device_poll_routes())
        .merge(routes::username_availability_api())
        .merge(routes::webhook_routes())
        .merge(routes::open_api())
        .merge(routes::public_listing_api())
        .merge(routes::cache_upload_api(&limits));
    let mut spec = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/api/v1", api)
        .merge(routes::proto_api())
        .merge(routes::metrics_api())
        .merge(routes::cache_metadata_routes())
        .merge(routes::narinfo_routes())
        .merge(routes::cache_routes())
        .merge(routes::cache_nar_file_listing_route())
        .merge(routes::cache_inspect())
        .merge(routes::cache_log())
        .merge(routes::cache_proto_route())
        .merge(routes::channel_routes())
        .nest("/scim/v2", routes::scim_routes())
        .into_openapi();

    if let Some(components) = &mut spec.components {
        components
            .schemas
            .values_mut()
            .for_each(set_time_fields_to_date_time_local);
    }
    forbid_unknown_request_fields(&mut spec)?;

    let mut seen = BTreeSet::new();
    for operation in operations_mut(&mut spec) {
        let id = operation
            .operation_id
            .clone()
            .ok_or(SpecError::MissingOperationId)?;
        if !seen.insert(id.clone()) {
            return Err(SpecError::RepeatedOperationId(id));
        }
    }
    Ok(spec)
}

pub fn api_spec_yaml() -> Result<String, SpecError> {
    api_spec()?
        .to_yaml()
        .map_err(|error| SpecError::Yaml(error.to_string()))
}

#[cfg(test)]
mod tests {
    const USER_NAME_PATH_PARAMS: &[&str] = &[
        "{cache}",
        "{name}",
        "{project}",
        "{task}",
        "{team}",
        "{user}",
    ];

    #[test]
    fn fixed_segments_do_not_conflict_with_parameters() {
        let spec = super::api_spec().unwrap();
        let paths: Vec<Vec<&str>> = spec
            .paths
            .paths
            .keys()
            .map(|path| path.split('/').collect())
            .collect();
        for param in USER_NAME_PATH_PARAMS {
            assert!(paths.iter().any(|path| path.contains(param)), "{param}");
        }
        for path in &paths {
            for (index, segment) in path.iter().enumerate() {
                if !USER_NAME_PATH_PARAMS.contains(segment) {
                    continue;
                }
                for other in &paths {
                    let conflicts = other.len() > index
                        && other[..index] == path[..index]
                        && !other[index].starts_with('{');
                    assert!(!conflicts, "{} hides {}", other.join("/"), path.join("/"));
                }
            }
        }
    }

    #[test]
    fn schemas_declare_times_without_an_offset() {
        let spec = super::api_spec().unwrap();
        let schemas = serde_json::to_string(&spec.components.unwrap().schemas).unwrap();
        assert!(schemas.contains(r#""format":"date-time-local""#));
        assert!(!schemas.contains(r#""format":"date-time""#));
    }

    #[test]
    fn only_request_schemas_forbid_unknown_fields() {
        let spec = serde_json::to_value(super::api_spec().unwrap()).unwrap();
        let schemas = &spec["components"]["schemas"];
        assert_eq!(
            schemas["CreateTriggerRequest"]["additionalProperties"],
            false
        );
        assert!(schemas["TriggerOut"]["additionalProperties"].is_null());
    }
}
