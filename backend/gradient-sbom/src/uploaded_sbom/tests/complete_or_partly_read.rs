/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

const UNLISTED: &str = "packages that the SBOM does not list";
const UNASSIGNED_FILES: &str = "files that the SBOM does not assign to a package";

fn two_packages() -> Value {
    json!([{ "bom-ref": "a", "name": "a" }, { "bom-ref": "b", "name": "b" }])
}

fn full_dependencies() -> Value {
    json!([
        { "ref": "app", "dependsOn": ["a", "b"] },
        { "ref": "a", "dependsOn": [] },
        { "ref": "b", "dependsOn": [] },
    ])
}

fn read_with_compositions(compositions: Value) -> LockFileReadResult {
    let primary = json!({ "bom-ref": "app", "name": "app", "version": "1.0" });
    let mut bom = cyclonedx(&primary, &two_packages(), &full_dependencies());
    bom["compositions"] = compositions;
    read(&bom.to_string())
}

#[test]
fn a_component_without_dependency_entry_is_unknown() {
    assert!(read_cyclonedx(&two_packages(), &full_dependencies()).records_dependencies);
    let entries = json!([{ "ref": "app" }, { "ref": "a" }]);
    let read_file = read_cyclonedx(&two_packages(), &entries);
    assert!(!read_file.records_dependencies);
    assert!(
        !read_file
            .packages
            .iter()
            .any(|package| package.dependencies_incomplete)
    );

    let primary = json!({ "bom-ref": "app", "name": "app", "version": "1.0" });
    let mut bom = cyclonedx(&primary, &two_packages(), &entries);
    bom["compositions"] = json!([{ "aggregate": "complete", "assemblies": ["app"] }]);
    assert_eq!(incomplete_names(&read(&bom.to_string())), ["b"]);
    bom["compositions"] = json!([{ "aggregate": "complete", "dependencies": ["b"] }]);
    assert_eq!(incomplete_names(&read(&bom.to_string())), [""; 0]);
}

#[test]
fn an_unknown_reference_is_a_missing_dependency() {
    let read = read_cyclonedx(
        &two_packages(),
        &json!([
            { "ref": "app", "dependsOn": ["a", "b", "urn:cdx:other/1#c"] },
            { "ref": "a" }, { "ref": "b" }, { "ref": "ghost", "dependsOn": ["a"] },
        ]),
    );
    assert_eq!(
        package(&read, "app").dependencies,
        ["a", "b", "ghost", "urn:cdx:other/1#c"]
    );
    assert!(!read.records_dependencies);
}

#[test]
fn an_id_of_two_different_components_is_a_missing_dependency() {
    let read = read_cyclonedx(
        &json!([
            { "bom-ref": "x", "name": "a" }, { "bom-ref": "x", "name": "b" },
            { "bom-ref": "y", "name": "c" }, { "bom-ref": "y", "name": "c", "purl": "pkg:cargo/c" },
        ]),
        &json!([{ "ref": "app", "dependsOn": ["x", "y"] }]),
    );
    assert_eq!(names(&read), ["app", "a", "b", "c"]);
    assert_eq!(package(&read, "app").dependencies, ["c", "x"]);
    assert_eq!(package(&read, "c").purl.as_deref(), Some("pkg:cargo/c"));
    assert!(!read.records_dependencies);
}

#[test]
fn a_service_is_no_missing_dependency() {
    let mut bom = cyclonedx(
        &json!({ "bom-ref": "app", "name": "app" }),
        &json!([{ "bom-ref": "key", "type": "cryptographic-asset", "name": "RSA" }]),
        &json!([{ "ref": "app", "dependsOn": ["db", "key"] }]),
    );
    bom["services"] = json!([{ "name": "api", "services": [{ "bom-ref": "db", "name": "db" }] }]);
    let read = read(&bom.to_string());
    assert_eq!(names(&read), ["app"]);
    assert!(read.packages[0].dependencies.is_empty());
    assert!(read.records_dependencies);
}

#[test]
fn compositions_can_say_that_packages_are_missing() {
    for aggregate in ["incomplete", "incomplete_first_party_only"] {
        for key in ["assemblies", "dependencies"] {
            let read = read_with_compositions(json!([{ "aggregate": aggregate, key: ["a"] }]));
            assert_eq!(package(&read, "a").dependencies, [UNLISTED]);
            assert_eq!(incomplete_names(&read), ["a"]);
        }
        let read = read_with_compositions(json!([{ "aggregate": aggregate }]));
        assert_eq!(package(&read, "app").dependencies, ["a", "b", UNLISTED]);
        assert!(!read.records_dependencies);
    }
    let unknown = read_with_compositions(json!([
        { "aggregate": "unknown", "dependencies": ["b"] },
        { "aggregate": "complete", "dependencies": ["app", "a", "b"] },
    ]));
    assert_eq!(package(&unknown, "app").dependencies, ["a", "b"]);
    assert_eq!(incomplete_names(&unknown), ["b"]);
    let not_specified = read_with_compositions(json!([{ "aggregate": "not_specified" }]));
    assert_eq!(package(&not_specified, "app").dependencies, ["a", "b"]);
    assert!(!not_specified.records_dependencies);
    for complete in [
        json!([{ "aggregate": "complete", "dependencies": ["app", "a", "b"] }]),
        json!([{ "aggregate": "incomplete", "vulnerabilities": ["CVE-1"] }]),
    ] {
        assert!(read_with_compositions(complete).records_dependencies);
    }
}

#[test]
fn an_incomplete_main_component_without_a_package_marks_no_other_package() {
    let primary = json!({ "bom-ref": "app", "name": "app" });
    let mut bom = cyclonedx(&primary, &two_packages(), &full_dependencies());
    for (aggregate, is_incomplete) in [("complete", false), ("unknown", true)] {
        bom["compositions"] = json!([{ "aggregate": aggregate, "dependencies": ["app"] }]);
        let read = read(&bom.to_string());
        assert_eq!(names(&read), ["a", "b"]);
        assert_eq!(incomplete_names(&read), [""; 0], "{aggregate}");
        assert_eq!(
            read.main_dependencies_incomplete, is_incomplete,
            "{aggregate}"
        );
    }

    bom["compositions"] = Value::Null;
    assert!(!read(&bom.to_string()).main_dependencies_incomplete);
}

#[test]
fn a_main_component_without_dependency_entry_is_unknown_even_if_it_is_no_package() {
    for primary in [
        json!({ "bom-ref": "app", "name": "app" }),
        json!({ "bom-ref": "app", "name": "app", "version": "1.0" }),
    ] {
        let entries = json!([{ "ref": "a", "dependsOn": ["b"] }, { "ref": "b" }]);
        let read = read(&cyclonedx(&primary, &two_packages(), &entries).to_string());
        assert!(!read.records_dependencies, "{primary}");
    }
}

#[test]
fn an_incomplete_main_component_with_a_package_marks_only_that_package() {
    let unknown = json!([{ "aggregate": "unknown", "dependencies": ["app"] }]);
    let read = read_with_compositions(unknown);
    assert_eq!(incomplete_names(&read), ["app"]);
    assert!(!read.main_dependencies_incomplete);
}

#[test]
fn a_statement_about_an_unknown_id_counts_for_the_whole_file_unless_it_is_complete() {
    for (statement, is_complete) in [
        ("complete", true),
        ("unknown", false),
        ("not_specified", false),
        ("incomplete", false),
    ] {
        for key in ["assemblies", "dependencies"] {
            let ghost = json!([{ "aggregate": statement, key: ["ghost"] }]);
            let read = read_with_compositions(ghost);
            assert_eq!(read.records_dependencies, is_complete, "{statement} {key}");
        }
    }
    for (statement, is_complete) in [
        ("complete", true),
        ("noAssertion", false),
        ("incomplete", false),
    ] {
        let read = read(&spdx3(&[
            spdx3_package("a"),
            spdx3_package("b"),
            spdx3_depends_on("a", &["b"], "complete"),
            spdx3_depends_on("b", &[], "complete"),
            spdx3_depends_on("ghost", &[], statement),
        ]));
        assert_eq!(read.records_dependencies, is_complete, "{statement}");
    }

    let primary = json!({ "bom-ref": "app", "name": "app", "version": "1.0" });
    let mut bom = cyclonedx(&primary, &two_packages(), &json!([{ "ref": "app" }]));
    bom["compositions"] = json!([{ "aggregate": "complete", "dependencies": ["ghost"] }]);
    assert!(!read(&bom.to_string()).records_dependencies);
}

#[test]
fn a_statement_about_a_service_changes_no_package() {
    let primary = json!({ "bom-ref": "app", "name": "app", "version": "1.0" });
    let mut bom = cyclonedx(&primary, &two_packages(), &full_dependencies());
    bom["services"] = json!([{ "bom-ref": "db", "name": "db" }]);
    let without_statement = read(&bom.to_string());
    bom["compositions"] = json!([{ "aggregate": "incomplete", "dependencies": ["db"] }]);
    assert_eq!(read(&bom.to_string()), without_statement);
    assert!(without_statement.records_dependencies);
}

#[test]
fn a_complete_file_has_unknown_dependencies_only_where_it_says_so() {
    let whole_file = json!({ "aggregate": "complete" });
    let only_a = json!({ "aggregate": "unknown", "dependencies": ["a"] });
    let any_other = json!({ "aggregate": "unknown" });
    let read_with = |compositions: &[&Value]| {
        let primary = json!({ "bom-ref": "app", "name": "app", "version": "1.0" });
        let mut bom = cyclonedx(&primary, &two_packages(), &json!([{ "ref": "app" }]));
        bom["compositions"] = json!(compositions);
        read(&bom.to_string())
    };
    assert_eq!(incomplete_names(&read_with(&[&whole_file])), [""; 0]);
    for compositions in [[&whole_file, &only_a], [&only_a, &whole_file]] {
        assert_eq!(incomplete_names(&read_with(&compositions)), ["a"]);
    }
    assert!(!read_with(&[&whole_file, &any_other]).records_dependencies);
}

#[test]
fn an_spdx_3_file_without_completeness_records_no_dependencies() {
    let mut depends_on = spdx3_depends_on("a", &["b"], "complete");
    let relationship = depends_on.as_object_mut().unwrap();
    relationship.remove("completeness");
    let read = read(&spdx3(&[
        spdx3_package("a"),
        spdx3_package("b"),
        depends_on,
    ]));
    assert!(!read.records_dependencies);
    assert!(
        !read
            .packages
            .iter()
            .any(|package| package.dependencies_incomplete)
    );
}

#[test]
fn unknown_completeness_applies_without_a_main_component() {
    for (aggregate, is_complete) in [
        ("complete", true),
        ("unknown", false),
        ("not_specified", false),
        ("incomplete", false),
    ] {
        let mut bom = cyclonedx(&Value::Null, &two_packages(), &full_dependencies());
        bom["dependencies"].as_array_mut().unwrap().remove(0);
        bom["compositions"] = json!([{ "aggregate": aggregate }]);
        let read = read(&bom.to_string());
        assert_eq!(read.records_dependencies, is_complete, "{aggregate}");
        assert_eq!(
            read.main_dependencies_incomplete, !is_complete,
            "{aggregate}"
        );
    }
}

#[test]
fn a_file_that_nothing_contains_belongs_to_the_main_package() {
    let files = json!([{ "SPDXID": "f", "fileName": "./bin/app", "fileTypes": ["BINARY"] }]);
    let packages = json!([{ "SPDXID": "b", "name": "b" }, { "SPDXID": "a", "name": "a", "versionInfo": "1.0" }]);
    let read_file_with = |relationships: &[(&str, &str, &str)]| {
        read(&spdx2(&packages, &files, relationships).to_string())
    };
    let with_main_package = read_file_with(&[
        ("SPDXRef-DOCUMENT", "DESCRIBES", "a"),
        ("a", "DEPENDS_ON", "NONE"),
        ("b", "DEPENDS_ON", "NONE"),
    ]);
    let files_of = |read: &LockFileReadResult, name: &str| -> Vec<String> {
        let files = package(read, name).files.iter();
        files.map(|file| file.path.clone()).collect()
    };
    assert_eq!(names(&with_main_package), ["b", "a"]);
    assert_eq!(files_of(&with_main_package, "a"), ["./bin/app"]);
    assert!(package(&with_main_package, "a").dependencies.is_empty());
    assert!(with_main_package.records_dependencies);

    let without_main_package =
        read_file_with(&[("a", "DEPENDS_ON", "NONE"), ("b", "DEPENDS_ON", "NONE")]);
    assert_eq!(names(&without_main_package), ["b", "a"]);
    assert_eq!(
        package(&without_main_package, "b").dependencies,
        [UNASSIGNED_FILES]
    );
    assert!(!without_main_package.records_dependencies);
}

fn assert_only_app_is_delivered(case: &str, read: &LockFileReadResult) {
    assert_eq!(names(read), ["app"], "{case}");
    let paths: Vec<&str> = read.packages[0]
        .files
        .iter()
        .map(|file| &*file.path)
        .collect();
    assert_eq!(paths, ["./bin/app"], "{case}");
    assert!(read.packages[0].dependencies.is_empty(), "{case}");
}

#[test]
fn files_of_undelivered_spdx_packages_belong_to_no_package() {
    let cases = [
        (
            "source package",
            vec![("source", "GENERATES", "app"), ("source", "CONTAINS", "f")],
        ),
        (
            "source package that contains another file",
            vec![
                ("f", "CONTAINS", "g"),
                ("source", "CONTAINS", "f"),
                ("source", "GENERATES", "app"),
            ],
        ),
        (
            "development package",
            vec![
                ("source", "DEV_DEPENDENCY_OF", "app"),
                ("source", "CONTAINS", "f"),
            ],
        ),
        ("source of the package", vec![("f", "GENERATES", "app")]),
        ("source of a file", vec![("f", "GENERATES", "bin")]),
        (
            "source of a source, last step first",
            vec![("g", "GENERATES", "app"), ("f", "GENERATES", "g")],
        ),
        (
            "source of a source, first step first",
            vec![("f", "GENERATES", "g"), ("g", "GENERATES", "app")],
        ),
        (
            "source of the development package",
            vec![
                ("source", "DEV_DEPENDENCY_OF", "app"),
                ("f", "GENERATES", "source"),
            ],
        ),
        (
            "source of two",
            vec![("f", "GENERATES", "bin"), ("f", "GENERATES", "app")],
        ),
        (
            "source of the package that needs an unknown file",
            vec![("f", "GENERATES", "app"), ("f", "DEPENDS_ON", "ghost")],
        ),
    ];
    for (case, links) in cases {
        let has = |id: &str| links.iter().any(|(from, _, to)| [from, to].contains(&&id));
        let mut packages = vec![json!({ "SPDXID": "app", "name": "app" })];
        let mut elements =
            vec![json!({ "type": "software_Package", "spdxId": "app", "name": "app" })];
        if has("source") {
            packages.push(
                json!({ "SPDXID": "source", "name": "source", "primaryPackagePurpose": "SOURCE" }),
            );
            elements.push(json!({
                "type": "software_Package", "spdxId": "source", "name": "source",
                "software_primaryPurpose": "source",
            }));
        }
        let mut files = Vec::new();
        for (id, path) in [
            ("bin", "./bin/app"),
            ("f", "./src/main.c"),
            ("g", "./src/main.o"),
        ] {
            if id == "bin" || has(id) {
                files.push(json!({ "SPDXID": id, "fileName": path }));
                elements.push(json!({ "type": "software_File", "spdxId": id, "name": path }));
            }
        }
        elements.push(json!({
            "type": "software_Sbom", "spdxId": "sbom", "rootElement": ["app"],
        }));
        elements.extend(links.iter().map(|(from, kind, to)| match *kind {
            "DEV_DEPENDENCY_OF" => json!({
                "type": "LifecycleScopedRelationship", "from": to, "to": [from],
                "relationshipType": "dependsOn", "scope": "development",
            }),
            kind => json!({
                "type": "Relationship", "from": from, "to": [to],
                "relationshipType": kind.to_ascii_lowercase().replace('_', ""),
            }),
        }));

        let describes = ("SPDXRef-DOCUMENT", "DESCRIBES", "app");
        let relationships: Vec<_> = [describes]
            .into_iter()
            .chain(links.iter().copied())
            .collect();
        let document = spdx2(&json!(packages), &json!(files), &relationships);
        assert_only_app_is_delivered(&format!("SPDX 2.3 {case}"), &read(&document.to_string()));

        let reversed: Vec<_> = relationships
            .iter()
            .map(|(from, kind, to)| match *kind {
                "GENERATES" => (*to, "GENERATED_FROM", *from),
                kind => (*from, kind, *to),
            })
            .collect();
        let document = spdx2(&json!(packages), &json!(files), &reversed);
        assert_only_app_is_delivered(
            &format!("SPDX 2.3 {case}, GENERATED_FROM"),
            &read(&document.to_string()),
        );
        assert_only_app_is_delivered(&format!("SPDX 3.0 {case}"), &read(&spdx3(&elements)));
    }
}

#[test]
fn files_of_excluded_cyclonedx_components_belong_to_no_package() {
    let path = "node_modules/jest/index.js";
    for (case, file) in [
        ("only a name", json!({ "type": "file", "name": path })),
        (
            "repeated values",
            json!({ "type": "file", "name": path, "version": "29.7.0" }),
        ),
        (
            "own values",
            json!({ "type": "file", "name": path, "version": "1", "publisher": "Jest" }),
        ),
        (
            "file in a file",
            json!({ "type": "file", "name": "node_modules", "components": [{ "type": "file", "name": path }] }),
        ),
        (
            "repeated component",
            json!({ "type": "library", "name": "jest", "version": "29.7.0" }),
        ),
    ] {
        let read = read(
            &cyclonedx(
                &json!({ "bom-ref": "app", "name": "app" }),
                &json!([
                    {
                        "name": "jest", "version": "29.7.0", "scope": "excluded",
                        "components": [file],
                    },
                    { "type": "file", "name": "./bin/app" },
                ]),
                &json!([{ "ref": "app" }]),
            )
            .to_string(),
        );
        assert_only_app_is_delivered(case, &read);
    }
}

#[test]
fn a_file_that_a_delivered_package_contains_is_kept() {
    let packages = json!([
        { "SPDXID": "app", "name": "app" },
        { "SPDXID": "source", "name": "source", "primaryPackagePurpose": "SOURCE" },
    ]);
    let files = json!([{ "SPDXID": "f", "fileName": "./main.py" }]);
    let relationships = [
        ("source", "GENERATES", "app"),
        ("source", "CONTAINS", "f"),
        ("app", "GENERATED_FROM", "f"),
        ("app", "CONTAINS", "f"),
    ];
    let read = read(&spdx2(&packages, &files, &relationships).to_string());
    assert_eq!(names(&read), ["app"]);
    assert_eq!(read.packages[0].files[0].path, "./main.py");
}

#[test]
fn a_file_before_all_packages_does_not_become_a_package() {
    let file = json!({ "type": "software_File", "spdxId": "f", "name": "./bin/app" });
    let read = read(&spdx3(&[file, spdx3_package("a")]));
    assert_eq!(names(&read), ["a"]);
    assert_eq!(package(&read, "a").dependencies, [UNASSIGNED_FILES]);
}

#[test]
fn a_file_as_main_component_does_not_become_a_package() {
    let main_file = json!({ "type": "file", "name": "firmware.bin" });
    let with_package = cyclonedx(&main_file, &json!([{ "name": "a" }]), &json!([]));
    let read = read(&with_package.to_string());
    assert_eq!(names(&read), ["a"]);
    assert_eq!(package(&read, "a").dependencies, [UNASSIGNED_FILES]);

    let only_file = cyclonedx(&main_file, &json!([]), &json!([]));
    let error = try_read(&only_file.to_string()).unwrap_err();
    assert!(error.starts_with("the file lists no packages. "), "{error}");
}

#[test]
fn a_file_with_only_source_packages_is_refused_with_the_reason() {
    let package = json!([{ "SPDXID": "s", "name": "s", "primaryPackagePurpose": "SOURCE" }]);
    let files = json!([{ "SPDXID": "f", "fileName": "./app" }]);
    let spdx2 = spdx2(&package, &files, &[("s", "GENERATES", "f")]).to_string();
    let spdx3 = spdx3(&[
        json!({ "type": "software_Package", "spdxId": "s", "name": "s", "software_primaryPurpose": "source" }),
        json!({ "type": "software_File", "spdxId": "f", "name": "./app" }),
        json!({ "type": "Relationship", "from": "s", "relationshipType": "generates", "to": ["f"] }),
    ]);
    for file in [spdx2, spdx3] {
        let error = try_read(&file).unwrap_err();
        assert!(
            error.starts_with("the file lists only source packages. "),
            "{error}"
        );
    }
}

#[test]
fn a_file_that_nothing_contains_keeps_its_missing_dependency() {
    let read = read_cyclonedx(
        &json!([
            { "bom-ref": "lost", "type": "file", "name": "lost" },
            { "bom-ref": "plain", "type": "file", "name": "plain" },
        ]),
        &json!([{ "ref": "app" }, { "ref": "lost", "dependsOn": ["ghost"] }]),
    );
    assert_eq!(names(&read), ["app"]);
    let app = package(&read, "app");
    assert_eq!(app.dependencies, ["ghost"]);
    let paths: Vec<_> = app.files.iter().map(|file| &*file.path).collect();
    assert_eq!(paths, ["lost", "plain"]);
}

#[test]
fn components_that_contain_each_other_do_not_get_lost() {
    let packages = json!([{ "SPDXID": "a", "name": "a" }, { "SPDXID": "b", "name": "a" }]);
    let contains = [("a", "CONTAINS", "b"), ("b", "CONTAINS", "a")];
    let found = read(&spdx2(&packages, &json!([]), &contains).to_string());
    assert_eq!(names(&found), ["a"]);

    let packages = json!([
        { "SPDXID": "a", "name": "a", "primaryPackagePurpose": "SOURCE" },
        { "SPDXID": "b", "name": "b", "primaryPackagePurpose": "SOURCE" },
    ]);
    let generates = [("a", "GENERATES", "b"), ("b", "GENERATES", "a")];
    let found = read(&spdx2(&packages, &json!([]), &generates).to_string());
    assert_eq!(names(&found), ["b"]);
}

#[test]
fn a_component_without_name_or_with_a_wrong_field_is_refused() {
    let component = |component: Value| {
        let app = json!({ "bom-ref": "app", "name": "app" });
        let bom = cyclonedx(&app, &json!([component]), &json!([]));
        try_read(&bom.to_string()).unwrap_err()
    };
    assert!(component(json!({ "version": "1.0" })).starts_with("component 2 has no name. "));
    assert!(
        component(json!({ "bom-ref": "pkg-1", "name": " " }))
            .starts_with("component \"pkg-1\" has no name. ")
    );
    let long_id = component(json!({ "bom-ref": "é\n".repeat(1_000) }));
    assert!(long_id.starts_with(&format!("component \"{}\" has no name. ", "é".repeat(100))));
    let app = json!({ "bom-ref": "app", "name": "app" });
    let bom = cyclonedx(&app, &json!([app, app, {}]), &json!([]));
    let error = try_read(&bom.to_string()).unwrap_err();
    assert!(error.starts_with("component 4 has no name. "), "{error}");
    assert!(
        component(json!({ "name": "a", "version": 1.0 }))
            .starts_with("the field \"version\" is no text. ")
    );
    assert!(
        component(json!({ "name": "a", "components": {} }))
            .starts_with("the field \"components\" is no list. ")
    );
    let no_packages = r#"{"bomFormat":"CycloneDX","specVersion":"1.6"}"#;
    assert!(
        try_read(no_packages)
            .unwrap_err()
            .starts_with("the file lists no packages. ")
    );
    let packages = r#"{"bomFormat":"CycloneDX","specVersion":"1.6","metadata":[]}"#;
    assert!(
        try_read(packages)
            .unwrap_err()
            .starts_with("the field \"metadata\" is no object. ")
    );
}

#[test]
fn a_reference_to_another_spdx_2_document_is_a_missing_dependency() {
    let packages = json!([{ "SPDXID": "a", "name": "a" }, { "SPDXID": "b", "name": "b" }]);
    let relationships = [
        ("SPDXRef-DOCUMENT", "DESCRIBES", "b"),
        ("a", "DEPENDS_ON", "DocumentRef-libs:SPDXRef-zlib"),
        ("a", "DEPENDS_ON", "NOASSERTION"),
        (
            "SPDXRef-DOCUMENT",
            "DESCRIBES",
            "DocumentRef-libs:SPDXRef-DOCUMENT",
        ),
    ];
    let read = read(&spdx2(&packages, &json!([]), &relationships).to_string());
    assert_eq!(
        package(&read, "a").dependencies,
        ["DocumentRef-libs:SPDXRef-zlib"]
    );
    assert_eq!(
        package(&read, "b").dependencies,
        ["DocumentRef-libs:SPDXRef-DOCUMENT"]
    );
    assert!(!read.records_dependencies);
}

#[test]
fn spdx_2_records_dependencies_only_when_it_says_none() {
    let packages = json!([{ "SPDXID": "a", "name": "a" }]);
    let none = spdx2(&packages, &json!([]), &[("a", "DEPENDS_ON", "NONE")]);
    assert!(read(&none.to_string()).records_dependencies);
    let nothing = spdx2(&packages, &json!([]), &[]);
    assert!(!read(&nothing.to_string()).records_dependencies);
}

#[test]
fn spdx_3_says_whether_dependencies_are_complete() {
    let none = "https://spdx.org/rdf/3.0.1/terms/Core/NoneElement";
    let document = |completeness: &str, target: &str| {
        read(&spdx3(&[
            spdx3_package("a"),
            spdx3_package("b"),
            spdx3_depends_on("a", &[target], completeness),
            spdx3_depends_on("b", &[none], "complete"),
        ]))
    };
    let complete = document("complete", "b");
    assert_eq!(package(&complete, "a").dependencies, ["b@1.0"]);
    assert!(complete.records_dependencies);

    let unknown = document("noAssertion", "b");
    assert_eq!(package(&unknown, "a").dependencies, ["b@1.0"]);
    assert_eq!(incomplete_names(&unknown), ["a"]);

    let incomplete = document("incomplete", "b");
    assert_eq!(package(&incomplete, "a").dependencies, ["b@1.0", UNLISTED]);
    assert_eq!(incomplete_names(&incomplete), ["a"]);

    let external = document("complete", "https://other.example/c");
    assert_eq!(
        package(&external, "a").dependencies,
        ["https://other.example/c"]
    );
    assert_eq!(incomplete_names(&external), ["a"]);
}

#[test]
fn an_element_of_an_spdx_3_sbom_that_the_file_lacks_is_missing() {
    let sbom = json!({
        "type": "software_Sbom", "spdxId": "sbom", "rootElement": ["a"],
        "element": ["a", "https://other.example/c", "https://spdx.org/licenses/MIT"],
    });
    let read = read(&spdx3(&[spdx3_package("b"), spdx3_package("a"), sbom]));
    assert_eq!(
        package(&read, "a").dependencies,
        ["https://other.example/c"]
    );
}

#[test]
fn spdx_3_field_names_of_the_tr_are_accepted() {
    let read = read(&spdx3(&[
        json!({
            "type": "software_Package", "spdxId": "a", "name": "a", "software_packageVersion": "1.0",
            "originatedBy": ["ann"],
            "externalIdentifers": [
                { "externalIdentifierType": "packageURL", "identifier": "pkg:cargo/a@1.0" },
                { "externalIdentifierType": "cpe23", "identifier": "cpe:2.3:a:a:a:1.0:*:*:*:*:*:*:*" },
            ],
        }),
        json!({
            "type": "Organization", "spdxId": "ann", "name": "Ann",
            "externalIdentifiers": [{ "externalIdentifierType": "email", "identifier": "ann@a.example" }],
        }),
        json!({ "type": "simpleLicensing_LicenseExpression", "spdxId": "mit", "simpleLicensing_licenseExpression": "MIT" }),
        json!({ "type": "Relationship", "spdxId": "r", "from": "a", "to": ["mit"], "relationshipType": "hasConcludedLicense" }),
    ]));
    let a = package(&read, "a");
    assert_eq!(a.ecosystem.as_deref(), Some("cargo"));
    assert_eq!(a.purl.as_deref(), Some("pkg:cargo/a@1.0"));
    assert!(a.cpe.is_some());
    assert_eq!(a.author.as_deref(), Some("Ann <ann@a.example>"));
    assert_eq!(a.license.as_deref(), Some("MIT"));
}
