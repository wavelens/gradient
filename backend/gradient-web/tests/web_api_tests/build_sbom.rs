/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::path::Path;

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_test_support::state::TestState;
use gradient_types::*;
use jsonschema::{Registry, Validator};
use serde_json::{Value, json};

const HELLO: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0-hello-2.12.1.drv";
const GLIBC: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0-glibc-2.40.drv";
const COMPILER: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0-gcc-15.2.0.drv";
const HELLO_OUT: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const GLIBC_OUT: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const COMPILER_OUT: &str = "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1";

struct BuiltProgram {
    db: TestDatabase,
    server: TestServer,
    address: String,
}

impl BuiltProgram {
    async fn new(public: bool) -> Self {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .repository("https://example.org/hello.git")
            .derivation(COMPILER)
            .pname("gcc")
            .output(COMPILER_OUT)
            .derivation(GLIBC)
            .pname("glibc")
            .output(GLIBC_OUT)
            .depends_on(COMPILER)
            .cached_output(GLIBC)
            .references(&[])
            .derivation(HELLO)
            .pname("hello")
            .output(HELLO_OUT)
            .depends_on(GLIBC)
            .job()
            .entry_point("packages.x86_64-linux.hello")
            .cached_output(HELLO)
            .references(&[(GLIBC_OUT, "glibc-2.40")])
            .into_database()
            .await;
        db.execute(&format!("UPDATE project SET public = {public}"))
            .await;
        db.execute(r#"UPDATE entry_point SET licenses = '[{"id": "GPL-3.0-or-later"}]'"#)
            .await;
        let build = db.job(evaluation, HELLO).await.expect("a build").id;
        let server = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .server();
        Self {
            db,
            server,
            address: format!("/api/v1/builds/{build}/sbom"),
        }
    }

    async fn download(&self, query: &str) -> TestResponse {
        self.server.get(&format!("{}{query}", self.address)).await
    }
}

fn schema(name: &str) -> Value {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gradient-sbom/fixtures/schemas")
        .join(name);
    let text = std::fs::read_to_string(file).expect("the schema exists");
    serde_json::from_str(&text).expect("the schema is JSON")
}

fn cyclonedx_validator() -> Validator {
    let mut registry = Registry::new();
    for name in ["spdx.schema.json", "jsf-0.82.schema.json"] {
        registry = registry
            .add(format!("http://cyclonedx.org/schema/{name}"), schema(name))
            .expect("the address is valid");
    }
    let registry = registry.prepare().expect("the schemas are valid");
    jsonschema::options()
        .with_registry(&registry)
        .should_validate_formats(true)
        .build(&schema("bom-1.6.schema.json"))
        .expect("the schema is valid")
}

fn valid_cyclonedx(response: &TestResponse) -> Value {
    response.assert_status(StatusCode::OK);
    assert_eq!(
        response.header("content-type"),
        "application/vnd.cyclonedx+json"
    );
    assert_eq!(
        response.header("content-disposition"),
        "attachment; filename=\"hello-2.12.1-sbom.cdx.json\""
    );
    let document: Value = response.json();
    let errors: Vec<String> = cyclonedx_validator()
        .iter_errors(&document)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert_eq!(errors, [] as [String; 0]);
    document
}

fn components(document: &Value) -> BTreeSet<(&str, bool)> {
    let components = document["components"].as_array().into_iter().flatten();
    components
        .map(|component| {
            let name = component["name"].as_str().unwrap_or_default();
            let not_delivered = json!({ "name": "gradient:delivered", "value": "false" });
            let properties = component["properties"].as_array();
            let is_delivered = properties.is_none_or(|list| !list.contains(&not_delivered));
            (name, is_delivered)
        })
        .collect()
}

#[tokio::test]
async fn the_plain_download_is_valid_cyclonedx_and_has_no_build_tools() {
    let f = BuiltProgram::new(true).await;
    let first = f.download("").await;
    let document = valid_cyclonedx(&first);
    assert_eq!(components(&document), BTreeSet::from([("glibc", true)]));
    let hello = &document["metadata"]["component"];
    assert_eq!([&hello["name"], &hello["version"]], ["hello", "2.12.1"]);
    assert_eq!(
        hello["licenses"],
        json!([{ "expression": "GPL-3.0-or-later", "acknowledgement": "concluded" }])
    );
    assert_eq!(document["metadata"].get("manufacturer"), None);
    assert_eq!(
        f.download("?build_dependencies=false").await.as_bytes(),
        first.as_bytes()
    );
    f.db.finish().await;
}

#[tokio::test]
async fn with_build_dependencies_it_has_them() {
    let f = BuiltProgram::new(true).await;
    let document = valid_cyclonedx(&f.download("?build_dependencies=true").await);
    assert_eq!(
        components(&document),
        BTreeSet::from([("gcc", false), ("glibc", true)])
    );
    let list = |list: &str| document[list].as_array().cloned().unwrap_or_default();
    let component = |name: &str| {
        let mut components = list("components").into_iter();
        components
            .find(|component| component["name"] == name)
            .expect("the component is listed")
    };
    let (gcc, glibc) = (component("gcc"), component("glibc"));
    assert_eq!(gcc["scope"], "excluded");
    assert_eq!(glibc["scope"], Value::Null);
    let needed_by_glibc = list("dependencies")
        .into_iter()
        .find(|dependency| dependency["ref"] == glibc["bom-ref"])
        .expect("the dependencies are listed");
    assert_eq!(needed_by_glibc["dependsOn"], json!([gcc["bom-ref"]]));
    f.db.finish().await;
}

#[tokio::test]
async fn an_anonymous_visitor_downloads_from_a_public_task_and_gets_404_from_a_private_one() {
    for (public, status) in [(true, StatusCode::OK), (false, StatusCode::NOT_FOUND)] {
        let f = BuiltProgram::new(public).await;
        for query in ["", "?build_dependencies=true"] {
            let response = f.download(query).await;
            assert_eq!(response.status_code(), status, "{}", response.text());
        }
        f.db.finish().await;
    }
}
