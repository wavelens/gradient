/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::ProductNameVersion;
use super::*;

#[test]
fn a_cyclonedx_1_5_file_gives_packages() {
    let read = read(CYCLONEDX_1_5);
    let hexyl = package(&read, "hexyl");
    assert_eq!(hexyl.version, "0.16.0");
    assert_eq!(hexyl.ecosystem.as_deref(), Some("cargo"));
    assert_eq!(hexyl.license.as_deref(), Some("MIT OR Apache-2.0"));
    assert_eq!(
        hexyl.author.as_deref(),
        Some("David Peter <mail@david-peter.de>")
    );
    assert!(hexyl.dependencies.contains(&"clap@4.5.20".to_owned()));
    assert_eq!(
        names(&read),
        [
            "hexyl",
            "anstyle",
            "anyhow",
            "clap",
            "clap_builder",
            "clap_lex",
            "libc",
            "strsim"
        ]
    );
    assert!(read.records_dependencies);
}

#[test]
fn a_cyclonedx_1_6_xml_file_gives_packages() {
    let read = read(CYCLONEDX_1_6);
    let hexyl = package(&read, "hexyl");
    assert_eq!(hexyl.version, "0.16.0");
    assert_eq!(hexyl.license.as_deref(), Some("MIT/Apache-2.0"));
    assert_eq!(
        hexyl.author.as_deref(),
        Some("David Peter <mail@david-peter.de>")
    );
    assert_eq!(
        hexyl.repository.as_deref(),
        Some("https://github.com/sharkdp/hexyl")
    );
    assert_eq!(
        hexyl.dependencies,
        ["anyhow@1.0.91", "clap@4.5.20", "libc@0.2.161"]
    );
    assert_eq!(
        package(&read, "anyhow").checksum.as_deref(),
        Some("sha256:c042108f3ed77fd83760a5fd79b53be043192bb3b9dba91d8c574c0ada7850c8")
    );
    assert!(read.records_dependencies);
}

#[test]
fn a_cyclonedx_1_7_file_gives_packages() {
    let read = read(CYCLONEDX_1_7);
    let hexyl = package(&read, "hexyl");
    assert_eq!(hexyl.version, "0.16.0");
    assert!(hexyl.license.is_some());
    assert!(hexyl.author.is_some());
    assert!(!hexyl.dependencies.is_empty());
    assert!(!names(&read).contains(&"pretty_assertions"));
}

#[test]
fn an_spdx_2_3_file_gives_packages() {
    let read = read(SPDX_2_3);
    assert_eq!(
        names(&read),
        [
            "Acme Charset API",
            "Acme Charset Core",
            "acme-report-library"
        ]
    );
    let example = package(&read, "acme-report-library");
    assert_eq!(example.version, "2.4.1");
    assert_eq!(example.license.as_deref(), Some("Apache-2.0"));
    assert_eq!(
        example.declared_license.as_deref(),
        Some("Apache-2.0 OR MIT")
    );
    assert_eq!(
        example.author.as_deref(),
        Some("Acme Foundation <https://github.com/acme/report-library>")
    );
    assert_eq!(
        example.dependencies,
        ["Acme Charset API", "Acme Charset Core"]
    );
    let files: Vec<&str> = example.files.iter().map(|file| &*file.path).collect();
    assert_eq!(
        files,
        [
            "./src/main/java/org/example/report/Report.java",
            "acme-report-library-2.4.1.jar"
        ]
    );
    assert_eq!(package(&read, "Acme Charset API").license, None);
    assert!(!read.records_dependencies);
}

#[test]
fn an_spdx_3_0_file_gives_packages() {
    let read = read(SPDX_3_0);
    assert_eq!(
        names(&read),
        [
            "acme-report-library",
            "Acme Charset API",
            "Acme Report Plugin"
        ]
    );
    let example = package(&read, "acme-report-library");
    assert_eq!(example.version, "2.4.1");
    assert_eq!(example.license.as_deref(), Some("Apache-2.0"));
    assert_eq!(
        example.declared_license.as_deref(),
        Some("Apache-2.0 OR MIT")
    );
    assert_eq!(
        example.author.as_deref(),
        Some("Acme Foundation <https://github.com/acme/report-library>")
    );
    let files: Vec<&str> = example.files.iter().map(|file| &*file.path).collect();
    assert_eq!(
        files,
        [
            "./src/main/java/org/example/report/Report.java",
            "acme-report-library-2.4.1.jar"
        ]
    );
    assert_eq!(example.dependencies, ["Acme Charset API@3.1.0"]);
    let plugin = package(&read, "Acme Report Plugin");
    assert_eq!(plugin.dependencies, ["acme-report-library@2.4.1"]);
    assert_eq!(plugin.license, None);
}

#[test]
fn a_supplier_sbom_that_follows_the_tr_loses_nothing() {
    let cyclonedx = read(SUPPLIER_CYCLONEDX);
    let mut spdx = read(SUPPLIER_SPDX);
    let firmware = package(&cyclonedx, "Router Firmware");
    assert_eq!(
        *firmware,
        LockFilePackage {
            name: "Router Firmware".into(),
            version: "4.2.0".into(),
            license: Some("GPL-2.0-only AND MIT".into()),
            declared_license: Some("(GPL-2.0-only OR BSD-3-Clause) AND MIT".into()),
            author: Some("Example Networks GmbH <sbom@networks.example>".into()),
            source: Some("https://networks.example/downloads/4.2.0/firmware-source.tar.gz".into()),
            purl: Some("pkg:generic/example-networks/router-firmware@4.2.0".into()),
            cpe: Some("cpe:2.3:o:example_networks:router_firmware:4.2.0:*:*:*:*:*:*:*".into()),
            dependencies: vec!["busybox@1.36.1".into(), "musl@1.2.5".into()],
            files: vec![PackageFile {
                path: "firmware.bin".into(),
                executable: true,
                archive: true,
                structured: true,
                sha512: Some("a1".repeat(64)),
                download_url: Some("https://networks.example/downloads/4.2.0/firmware.bin".into()),
                ..PackageFile::default()
            }],
            ..LockFilePackage::default()
        }
    );
    assert_eq!(names(&cyclonedx), ["Router Firmware", "busybox", "musl"]);
    assert!(cyclonedx.records_dependencies);
    for package in &mut spdx.packages {
        if package.name != "Router Firmware" {
            package.declared_license = None;
        }
    }
    assert_eq!(spdx, cyclonedx);
}

#[test]
fn a_file_of_a_package_is_no_package() {
    let read = read_cyclonedx(
        &json!([{
            "bom-ref": "tool", "type": "application", "name": "tool", "version": "2.0",
            "licenses": [{ "license": { "id": "MIT" } }],
            "manufacturer": { "name": "Tools", "url": ["https://tools.example"] },
            "components": [{
                "bom-ref": "tool-file", "type": "file", "name": "bin/tool", "version": "2.0",
                "licenses": [{ "license": { "id": "MIT" } }],
                "manufacturer": { "name": "Tools", "url": ["https://tools.example"] },
                "externalReferences": [{
                    "type": "distribution", "url": "https://tools.example/tool",
                    "hashes": [{ "alg": "SHA-512", "content": "D4".repeat(64) }],
                }],
                "properties": [
                    { "name": "bsi:component:filename", "value": "bin/tool" },
                    { "name": "bsi:component:executable", "value": "executable" },
                    { "name": "bsi:component:archive", "value": "no archive" },
                    { "name": "bsi:component:structured", "value": "unstructured" },
                ],
            }],
        }, { "bom-ref": "python", "type": "library", "name": "python", "version": "3.14" }]),
        &json!([
            { "ref": "app", "dependsOn": ["tool-file"] },
            { "ref": "tool" },
            { "ref": "tool-file", "dependsOn": ["python"] },
            { "ref": "python" },
        ]),
    );
    assert_eq!(names(&read), ["app", "tool", "python"]);
    assert_eq!(package(&read, "app").dependencies, ["tool@2.0"]);
    let tool = package(&read, "tool");
    assert_eq!(tool.dependencies, ["python@3.14"]);
    assert_eq!(
        tool.files,
        [PackageFile {
            path: "bin/tool".into(),
            executable: true,
            sha512: Some("d4".repeat(64)),
            download_url: Some("https://tools.example/tool".into()),
            ..PackageFile::default()
        }]
    );
    assert!(read.records_dependencies);
}

#[test]
fn the_download_address_of_a_file_is_read_from_every_format() {
    let address = "https://tools.example/tool";
    let addresses = |read: &LockFileReadResult| -> Vec<Option<String>> {
        let files = &package(read, "tool").files;
        files.iter().map(|file| file.download_url.clone()).collect()
    };
    for (location, expected) in [
        (address, Some(address.to_owned())),
        ("NOASSERTION", None),
        ("NONE", None),
    ] {
        let packages = json!([{
            "SPDXID": "tool", "name": "tool", "packageFileName": "tool",
            "downloadLocation": location,
        }]);
        let read = read(&spdx2(&packages, &json!([]), &[]).to_string());
        assert_eq!(addresses(&read), [expected], "{location}");
        assert_eq!(package(&read, "tool").source, None);
    }

    let reference = |kind: &str| json!([{ "externalRefType": kind, "locator": [address] }]);
    for (field, value, expected) in [
        (
            "externalRef",
            reference("binaryArtifact"),
            Some(address.to_owned()),
        ),
        ("binaryArtifact", json!(address), Some(address.to_owned())),
        ("externalRef", reference("sourceArtifact"), None),
    ] {
        let mut file = json!({ "type": "software_File", "spdxId": "f", "name": "tool" });
        file[field] = value;
        let contains = json!({
            "type": "Relationship", "spdxId": "r", "from": "tool", "to": ["f"],
            "relationshipType": "hasDistributionArtifact",
        });
        let read = read(&spdx3(&[
            spdx3_package("app"),
            spdx3_depends_on("app", &["tool"], "complete"),
            spdx3_package("tool"),
            file,
            contains,
        ]));
        assert_eq!(addresses(&read), [expected], "{field}");
    }
}

#[test]
fn a_file_with_own_values_stays_a_package() {
    let read = read_cyclonedx(
        &json!([{
            "bom-ref": "tool", "name": "tool", "version": "2.0",
            "components": [
                { "bom-ref": "zlib", "type": "file", "name": "libz.so", "version": "1.3" },
                { "bom-ref": "data", "type": "file", "name": "data.db" },
            ],
        }]),
        &json!([]),
    );
    assert_eq!(names(&read), ["app", "tool", "libz.so"]);
    assert_eq!(package(&read, "tool").files[0].path, "data.db");
    assert_eq!(package(&read, "libz.so").files[0].path, "libz.so");
    assert_eq!(package(&read, "tool").dependencies, ["libz.so@1.3"]);
}

#[test]
fn a_part_with_the_values_of_its_package_is_no_package() {
    let part = |id: &str, version: &str| json!({ "bom-ref": id, "name": "tool", "version": version, "purl": format!("pkg:cargo/tool@{version}#src/{id}.rs") });
    let read = read_cyclonedx(
        &json!([{
            "bom-ref": "tool", "name": "tool", "version": "2.0", "purl": "pkg:cargo/tool@2.0",
            "components": [part("main", "2.0"), part("old", "1.0")],
        }]),
        &json!([]),
    );
    let versions: Vec<&str> = read.packages.iter().map(|p| &*p.version).collect();
    assert_eq!(versions, ["1.0", "2.0", "1.0"]);
}

#[test]
fn development_only_components_stay_when_a_delivered_one_needs_them() {
    let excluded = |name: &str| json!({ "bom-ref": name, "name": name, "scope": "excluded" });
    let read = read_cyclonedx(
        &json!([excluded("test-runner"), excluded("macro"), { "bom-ref": "ring", "name": "ring" }]),
        &json!([
            { "ref": "app", "dependsOn": ["ring", "test-runner", "macro"] },
            { "ref": "ring", "dependsOn": ["macro"] },
            { "ref": "macro" },
        ]),
    );
    assert_eq!(names(&read), ["app", "macro", "ring"]);
    assert_eq!(package(&read, "app").dependencies, ["ring"]);
    assert!(read.records_dependencies);
}

#[test]
fn spdx_dependencies_for_tests_and_tools_for_builds_are_left_out() {
    let packages = json!([
        { "SPDXID": "a", "name": "a" }, { "SPDXID": "junit", "name": "junit" },
        { "SPDXID": "gcc", "name": "gcc" }, { "SPDXID": "b", "name": "b" },
    ]);
    let read = read(
        &spdx2(
            &packages,
            &json!([]),
            &[
                ("junit", "TEST_DEPENDENCY_OF", "a"),
                ("gcc", "BUILD_TOOL_OF", "a"),
                ("b", "BUILD_DEPENDENCY_OF", "a"),
            ],
        )
        .to_string(),
    );
    assert_eq!(names(&read), ["a", "b"]);
    assert_eq!(package(&read, "a").dependencies, ["b"]);
}

#[test]
fn an_spdx_3_dependency_for_the_build_may_be_part_of_the_product() {
    let depends_on = |name: &str, scope: &str| {
        let mut relationship = spdx3_depends_on("app", &[name], "complete");
        relationship["type"] = json!("LifecycleScopedRelationship");
        relationship["scope"] = json!(scope);
        relationship
    };
    let read = read(&spdx3(&[
        spdx3_package("app"),
        spdx3_package("static-library"),
        spdx3_package("test-runner"),
        depends_on("static-library", "build"),
        depends_on("test-runner", "test"),
    ]));
    assert_eq!(names(&read), ["app", "static-library"]);
    assert_eq!(package(&read, "app").dependencies, ["static-library@1.0"]);
}

#[test]
fn a_placeholder_is_no_version() {
    for version in ["UNKNOWN", "unknown", "NOASSERTION"] {
        let component = json!({ "bom-ref": "tool", "name": "tool", "version": version });
        let from_cyclonedx = read_cyclonedx(&json!([component]), &json!([]));
        assert_eq!(package(&from_cyclonedx, "tool").version, "");

        let packages = json!([{ "SPDXID": "tool", "name": "tool", "versionInfo": version }]);
        let from_spdx = read(&spdx2(&packages, &json!([]), &[]).to_string());
        assert_eq!(package(&from_spdx, "tool").version, "");
    }
}

#[test]
fn spdx_relationships_give_dependencies_in_both_directions() {
    let packages = json!([
        { "SPDXID": "a", "name": "a", "versionInfo": "1.0" }, { "SPDXID": "b", "name": "b" },
        { "SPDXID": "c", "name": "c" }, { "SPDXID": "d", "name": "d" },
    ]);
    let files = json!([{
        "SPDXID": "f", "fileName": "bin/a", "fileTypes": ["BINARY"],
        "checksums": [{ "algorithm": "SHA512", "checksumValue": "ab".repeat(64) }],
    }]);
    let read = read(
        &spdx2(
            &packages,
            &files,
            &[
                ("SPDXRef-DOCUMENT", "DESCRIBES", "a"),
                ("b", "DEPENDENCY_OF", "a"),
                ("c", "OPTIONAL_DEPENDENCY_OF", "a"),
                ("f", "STATIC_LINK", "d"),
                ("f", "CONTAINED_BY", "a"),
                ("a", "OTHER", "unknown"),
            ],
        )
        .to_string(),
    );
    let a = package(&read, "a");
    assert_eq!(a.dependencies, ["b", "d"]);
    assert_eq!(a.optional_dependencies, ["c"]);
    assert_eq!(a.files[0].path, "bin/a");
    assert!(a.files[0].executable);
}

#[test]
fn the_folder_that_a_tool_scanned_is_no_package() {
    let folder = json!({ "bom-ref": "folder", "type": "application", "name": "/build/app" });
    let bom = cyclonedx(
        &folder,
        &json!([
            {
                "bom-ref": "lock", "type": "application", "name": "Cargo.lock",
                "properties": [{ "name": "aquasecurity:trivy:Class", "value": "lang-pkgs" }],
            },
            { "bom-ref": "ring", "name": "ring", "version": "0.17.0" },
        ]),
        &json!([
            { "ref": "folder", "dependsOn": ["lock"] },
            { "ref": "lock", "dependsOn": ["ring"] },
            { "ref": "ring", "dependsOn": [] },
        ]),
    );
    let found = read(&bom.to_string());
    assert_eq!(names(&found), ["ring"]);
    assert!(found.records_dependencies);

    let only_folder = cyclonedx(&folder, &json!([]), &json!([]));
    assert_eq!(names(&read(&only_folder.to_string())), ["/build/app"]);
}

#[test]
fn licenses_are_joined_by_their_role() {
    let license_of = |licenses: Value| {
        let read = read_cyclonedx(
            &json!([{ "bom-ref": "a", "name": "a", "licenses": licenses }]),
            &json!([]),
        );
        let package = package(&read, "a").clone();
        (package.license, package.declared_license)
    };
    let text = |license: &str| Some(license.to_owned());
    assert_eq!(
        license_of(json!([
            { "license": { "id": "MIT" } },
            { "license": { "name": "Apache-2.0 OR ISC" } },
            { "license": { "id": "MIT" } },
        ])),
        (text("MIT AND (Apache-2.0 OR ISC)"), None)
    );
    assert_eq!(
        license_of(json!([{ "license": { "id": "ISC", "acknowledgement": "declared" } }])),
        (text("ISC"), text("ISC"))
    );
    assert_eq!(
        license_of(json!([{ "expression": "NOASSERTION" }])),
        (None, None)
    );
}

const LICENSE_OF_SUPPLIER: &str = "Only customers of Acme may use this program.";

fn spdx3_licenses(package: &str, kind: &str, target: &str) -> [Value; 3] {
    let id = |name: &str| format!("{package}-{kind}-{name}");
    [
        json!({
            "type": "simplelicensing_LicenseExpression", "spdxId": id("license"),
            "simplelicensing_licenseExpression": "MIT AND LicenseRef-1",
            "simplelicensing_customIdToUri": [
                { "type": "DictionaryEntry", "key": "LicenseRef-1", "value": id("text") },
            ],
        }),
        json!({
            "type": "simplelicensing_SimpleLicensingText", "spdxId": id("text"),
            "name": target, "simplelicensing_licenseText": LICENSE_OF_SUPPLIER,
        }),
        json!({
            "type": "Relationship", "spdxId": id("relationship"), "from": package,
            "relationshipType": kind, "to": [id("license")],
        }),
    ]
}

#[test]
fn a_license_of_the_supplier_has_its_name_and_text() {
    let packages = json!([
        { "SPDXID": "a", "name": "a", "licenseConcluded": "MIT AND (LicenseRef-1 OR LicenseRef-2)" },
        { "SPDXID": "b", "name": "b", "licenseDeclared": "LicenseRef-3" },
        { "SPDXID": "c", "name": "c", "licenseDeclared": "LicenseRef-scancode-issl-2018" },
        { "SPDXID": "d", "name": "d", "licenseConcluded": "MIT", "licenseDeclared": "LicenseRef-1" },
    ]);
    let mut document = spdx2(&packages, &json!([]), &[]);
    document["hasExtractedLicensingInfos"] = json!([
        { "licenseId": "LicenseRef-1", "name": "Acme EULA", "extractedText": LICENSE_OF_SUPPLIER },
        { "licenseId": "LicenseRef-2", "name": "NOASSERTION", "extractedText": "ä".repeat(9_000) },
    ]);
    let spdx2 = read(&document.to_string());
    let license = package(&spdx2, "a").license.as_deref().unwrap();
    let expected = format!(
        "MIT AND (LicenseRef-1 OR LicenseRef-2)\n\nLicenseRef-1: Acme EULA\n{LICENSE_OF_SUPPLIER}\n\nLicenseRef-2\nää"
    );
    assert!(license.starts_with(&expected), "{license}");
    assert!(license.len() < 5_000, "{}", license.len());
    let license_of = |name: &str| package(&spdx2, name).license.clone().unwrap();
    assert_eq!(license_of("b"), "LicenseRef-3");
    assert_eq!(license_of("c"), "LicenseRef-scancode-issl-2018");

    let mut elements = vec![spdx3_package("a"), spdx3_package("b")];
    elements.extend(spdx3_licenses("a", "hasConcludedLicense", "Acme EULA"));
    elements.extend(spdx3_licenses("b", "hasDeclaredLicense", "Other EULA"));
    let spdx3 = read(&spdx3(&elements));
    for (name, title) in [("a", "Acme EULA"), ("b", "Other EULA")] {
        assert_eq!(
            package(&spdx3, name).license.as_deref(),
            Some(&*format!(
                "MIT AND LicenseRef-1\n\nLicenseRef-1: {title}\n{LICENSE_OF_SUPPLIER}"
            ))
        );
    }
    for read in [&spdx2, &spdx3] {
        let b = package(read, "b");
        assert_eq!(b.declared_license, b.license);
    }
    let declared = package(&spdx2, "d").declared_license.as_deref();
    assert_eq!(
        declared,
        Some(&*format!(
            "LicenseRef-1\n\nLicenseRef-1: Acme EULA\n{LICENSE_OF_SUPPLIER}"
        ))
    );
}

#[test]
fn a_license_text_that_is_cut_is_marked() {
    let license_with_text = |text: &str| {
        let packages = json!([{ "SPDXID": "a", "name": "a", "licenseConcluded": "LicenseRef-1" }]);
        let mut document = spdx2(&packages, &json!([]), &[]);
        document["hasExtractedLicensingInfos"] =
            json!([{ "licenseId": "LicenseRef-1", "name": "Acme", "extractedText": text }]);
        let mut elements = vec![spdx3_package("a")];
        elements.extend(spdx3_licenses("a", "hasConcludedLicense", "Acme"));
        elements[1]["simplelicensing_licenseExpression"] = json!("LicenseRef-1");
        elements[2]["simplelicensing_licenseText"] = json!(text);
        let [spdx2, spdx3] = [document.to_string(), spdx3(&elements)]
            .map(|file| package(&read(&file), "a").license.clone().unwrap());
        assert_eq!(spdx2, spdx3);
        spdx2
    };
    let short = "ä".repeat(2_000);
    assert_eq!(
        license_with_text(&short),
        format!("LicenseRef-1\n\nLicenseRef-1: Acme\n{short}")
    );
    for length in [2_040, 3_000, 9_000] {
        let [first, second] =
            ["a", "b"].map(|end| license_with_text(&format!("{}{end}", "ä".repeat(length))));
        assert_ne!(first, second);
        let (start, hash) = first.split_once("ä… ").unwrap();
        assert!(!start.contains('…'));
        assert_eq!(hash.len(), 16);
        assert!(first.len() < 4_200, "{}", first.len());
    }
}

#[test]
fn a_license_of_the_scancode_list_gets_no_text() {
    for (reference, has_text) in [
        ("LicenseRef-scancode-issl-2018", false),
        ("LicenseRef-scancode-is-not-in-the-list", true),
    ] {
        let expression = format!("MIT AND {reference}");
        let packages = json!([{ "SPDXID": "a", "name": "a", "licenseConcluded": expression }]);
        let mut document = spdx2(&packages, &json!([]), &[]);
        document["hasExtractedLicensingInfos"] =
            json!([{ "licenseId": reference, "extractedText": LICENSE_OF_SUPPLIER }]);
        let mut elements = vec![spdx3_package("a")];
        elements.extend(spdx3_licenses("a", "hasConcludedLicense", "ISSL"));
        elements[1]["simplelicensing_licenseExpression"] = json!(expression);
        elements[1]["simplelicensing_customIdToUri"][0]["key"] = json!(reference);
        for read in [read(&document.to_string()), read(&spdx3(&elements))] {
            let license = package(&read, "a").license.as_deref().unwrap();
            assert_eq!(license.contains(LICENSE_OF_SUPPLIER), has_text, "{license}");
            assert!(license.starts_with(&expression));
        }
    }
}

#[test]
fn a_text_that_is_too_long_is_shortened_and_no_wrong_address_is_read() {
    let long = "n".repeat(20_000);
    let address = format!("https://a.example/{long}");
    let components = json!([
        {
            "bom-ref": format!("{long}1"), "name": format!("{long}1"),
            "purl": format!("pkg:npm/{long}"), "cpe": format!("cpe:2.3:a:{long}"),
            "externalReferences": [
                { "type": "vcs", "url": address }, { "type": "source-distribution", "url": address },
                { "type": "website", "url": address },
            ],
            "manufacturer": { "name": "Acme", "url": [address] },
        },
        { "bom-ref": format!("{long}2"), "name": format!("  {long}2  ") },
        { "bom-ref": "b", "name": "b" },
    ]);
    let dependencies = json!([{ "ref": "b", "dependsOn": [format!("{long}2")] }]);
    let read = read_cyclonedx(&components, &dependencies);
    let [_, first, second, b] = &read.packages[..] else {
        panic!("{}", read.packages.len());
    };
    assert!(first.name.starts_with(&long[..16_384]) && first.name.len() < 16_500);
    assert_ne!(first.name, second.name);
    assert_eq!(b.dependencies, [&*second.name]);
    assert_eq!(first.author.as_deref(), Some("Acme"));
    for value in [&first.purl, &first.cpe, &first.repository, &first.source] {
        assert_eq!(*value, None);
    }

    let component = json!([{
        "type": "file", "name": "a.bin", "version": "1.0",
        "externalReferences": [{ "type": "distribution", "url": address }],
    }]);
    let read = read_cyclonedx(&component, &json!([]));
    assert_eq!(package(&read, "a.bin").files[0].path, "a.bin");
    assert_eq!(package(&read, "a.bin").files[0].download_url, None);

    let whitespace = " ".repeat(20_000);
    let component = json!([{ "name": format!("{whitespace}a{whitespace}") }]);
    let read = read_cyclonedx(&component, &json!([]));
    assert_eq!(names(&read), ["app", "a"]);
}

#[test]
fn a_creator_name_of_brackets_is_no_creator() {
    let components = json!([
        { "name": "a", "publisher": "<>" },
        { "name": "b", "supplier": { "name": "\"<\"", "url": ["https://b.example"] } },
    ]);
    let read = read_cyclonedx(&components, &json!([]));
    assert_eq!(package(&read, "a").author, None);
    let creator = package(&read, "b").author.as_deref();
    assert_eq!(creator, Some("https://b.example"));
}

#[test]
fn a_version_that_is_too_long_for_the_schema_is_not_read() {
    for (length, is_read) in [(1024, true), (1025, false)] {
        let version = "ä".repeat(length);
        let expected = if is_read { &*version } else { "" };
        let component = json!([{ "bom-ref": "a", "name": "a", "version": version }]);
        let dependencies = json!([{ "ref": "app", "dependsOn": ["a"] }]);
        let cyclonedx = read_cyclonedx(&component, &dependencies);
        assert_eq!(package(&cyclonedx, "a").version, expected);
        let needed = &package(&cyclonedx, "app").dependencies[0];
        assert_eq!(needed.starts_with("a@"), is_read);

        let packages = json!([{ "SPDXID": "a", "name": "a", "versionInfo": version }]);
        let spdx2 = read(&spdx2(&packages, &json!([]), &[]).to_string());
        assert_eq!(package(&spdx2, "a").version, expected);
        let mut element = spdx3_package("a");
        element["software_packageVersion"] = version.as_str().into();
        let spdx3 = read(&spdx3(&[element]));
        assert_eq!(package(&spdx3, "a").version, expected);
    }
}

#[test]
fn the_creator_with_an_address_comes_first() {
    let author_of = |fields: Value| {
        let mut component = json!({ "bom-ref": "a", "name": "a" });
        component
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let read = read_cyclonedx(&json!([component]), &json!([]));
        package(&read, "a").author.clone().unwrap_or_default()
    };
    assert_eq!(
        author_of(json!({
            "manufacturer": { "name": "No Address" },
            "supplier": { "name": "Anchore, Inc", "url": ["https://anchore.com"], "contact": [{ "email": "a@anchore.com" }] },
        })),
        "\"Anchore, Inc\" <a@anchore.com>"
    );
    assert_eq!(
        author_of(json!({ "author": "Ann, Bob <bob@b.example>, Eve <e@e.example>" })),
        "\"Ann, Bob\" <bob@b.example>"
    );
    assert_eq!(
        author_of(json!({
            "authors": [{ "name": "Ann" }],
            "externalReferences": [{ "type": "website", "url": "https://a.example" }],
        })),
        "Ann <https://a.example>"
    );
    assert_eq!(author_of(json!({ "publisher": "Ann" })), "Ann");
}

#[test]
fn xml_and_json_give_the_same_packages() {
    let xml = r#"<?xml version="1.0"?>
<b:bom xmlns:b="http://cyclonedx.org/schema/bom/1.6" xmlns:x="https://x.example" version="1">
  <b:components>
    <b:component type="library" bom-ref="a">
      <b:manufacturer>
        <b:name>A &amp; B</b:name><b:url>https://a.example</b:url><b:url>https://b.example</b:url>
        <b:contact><b:name>Ann</b:name></b:contact><b:contact><b:email>ann@a.example</b:email></b:contact>
      </b:manufacturer>
      <x:name>other</x:name>
      <b:name><![CDATA[a<b]]></b:name><b:version>1&#46;0</b:version>
      <b:licenses><b:expression acknowledgement="declared">MIT</b:expression></b:licenses>
      <b:externalReferences><b:reference type="vcs"><b:url>https://git.example/a</b:url></b:reference></b:externalReferences>
      <b:properties><b:property name="bsi:component:filename">a.so</b:property></b:properties>
      <x:components><b:component type="library"><b:name>hidden</b:name></b:component></x:components>
    </b:component>
    <b:component type="library" bom-ref="b"><b:name>b</b:name></b:component>
    <b:component type="library" bom-ref="c"><b:name>c</b:name></b:component>
  </b:components>
  <b:dependencies>
    <b:dependency ref="a"><b:dependency ref="b"><b:dependency ref="c"/></b:dependency></b:dependency>
    <b:dependency ref="c"/>
  </b:dependencies>
  <b:compositions>
    <b:composition><b:aggregate>complete</b:aggregate><b:assemblies><b:assembly ref="a"/></b:assemblies></b:composition>
    <b:composition><b:aggregate>unknown</b:aggregate><b:dependencies><b:dependency ref="c"/></b:dependencies></b:composition>
  </b:compositions>
</b:bom>"#;
    let json = json!({
        "bomFormat": "CycloneDX", "specVersion": "1.6",
        "components": [
            {
                "bom-ref": "a", "type": "library", "name": "a<b", "version": "1.0",
                "manufacturer": { "name": "A & B", "url": ["https://a.example"], "contact": [{ "email": "ann@a.example" }] },
                "licenses": [{ "expression": "MIT", "acknowledgement": "declared" }],
                "externalReferences": [{ "type": "vcs", "url": "https://git.example/a" }],
                "properties": [{ "name": "bsi:component:filename", "value": "a.so" }],
            },
            { "bom-ref": "b", "type": "library", "name": "b" },
            { "bom-ref": "c", "type": "library", "name": "c" },
        ],
        "dependencies": [
            { "ref": "a", "dependsOn": ["b"] }, { "ref": "b", "dependsOn": ["c"] }, { "ref": "c" },
        ],
        "compositions": [{ "aggregate": "unknown", "dependencies": ["c"] }],
    });
    let from_xml = read(xml);
    assert_eq!(from_xml, read(&json.to_string()));
    assert_eq!(package(&from_xml, "a<b").dependencies, ["b"]);
    assert_eq!(incomplete_names(&from_xml), ["c"]);
}

#[test]
fn an_upload_is_accepted_as_an_answer() {
    for text in [
        CYCLONEDX_1_5,
        CYCLONEDX_1_6,
        SPDX_2_3,
        SPDX_3_0,
        SUPPLIER_SPDX,
    ] {
        let result = read(text);
        let answer = AnswerContent::UploadedSbom(result);
        let stored = serde_json::to_value(&answer).unwrap();
        assert_eq!(AnswerContent::from_json(&stored), Some(answer));
    }
}

#[test]
fn an_older_format_names_the_accepted_ones() {
    let accepted =
        "File old.json needs to be JSON or XML CycloneDX 1.4 or later, or JSON SPDX 2.3 or 3.0.";
    for (text, reason) in [
        (
            r#"{"bomFormat":"CycloneDX","specVersion":"1.3"}"#,
            "the file is in the format CycloneDX 1.3",
        ),
        (
            r#"<bom xmlns="http://cyclonedx.org/schema/bom/1.2"/>"#,
            "line 1: the file lists no packages",
        ),
        (
            r#"<bom xmlns="http://cyclonedx.org/schema/bom/1.2"></bom>"#,
            "the file is in the format CycloneDX 1.2",
        ),
        (
            r#"{"spdxVersion":"SPDX-2.2"}"#,
            "the file is in the format SPDX-2.2",
        ),
        (
            r#"{"@graph":[{"specVersion":"3.1.0"}]}"#,
            "the file is in the format SPDX 3.1.0",
        ),
        ("{\n\"name\": }", "line 2: expected value"),
        ("{}", "the file is no SBOM"),
        ("[]", "the file is no SBOM"),
        ("<html></html>", "line 1: the file is no SBOM"),
        ("SPDXVersion: SPDX-2.3", "line 1: expected value"),
        ("", "line 1: EOF while parsing a value"),
    ] {
        assert_eq!(
            read_uploaded_sbom("uploads/old.json", text.as_bytes()),
            Err(format!("{reason}. {accepted}"))
        );
    }
}

#[test]
fn the_product_that_an_sbom_describes_is_named() {
    let product = |text: &str| read_uploaded_sbom("supplier.json", text.as_bytes()).unwrap();
    let named = |name: &str, version: &str| {
        Some(ProductNameVersion {
            name: name.to_owned(),
            version: Some(version.to_owned()),
        })
    };
    for text in [CYCLONEDX_1_5, CYCLONEDX_1_6, CYCLONEDX_1_7] {
        assert_eq!(product(text).product, named("hexyl", "0.16.0"));
    }
    for text in [SPDX_2_3, SPDX_3_0] {
        let library = named("acme-report-library", "2.4.1");
        assert_eq!(product(text).product, library);
    }
    for text in [SUPPLIER_CYCLONEDX, SUPPLIER_SPDX] {
        assert_eq!(product(text).product, named("Router Firmware", "4.2.0"));
    }
    let library = json!([{ "type": "library", "name": "zlib", "version": "1.3" }]);
    let mut document = cyclonedx(&Value::Null, &library, &json!([]));
    assert_eq!(product(&document.to_string()).product, None);
    document["metadata"]["component"] = json!({ "type": "application", "name": "app" });
    let of_app = product(&document.to_string()).product.unwrap();
    assert_eq!((&*of_app.name, of_app.version), ("app", None));
}
