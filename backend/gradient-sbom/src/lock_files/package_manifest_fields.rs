/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde_json::Value;

use gradient_lockfile_reader::package_manifest_fields::{format_author, npm_license};
use gradient_lockfile_reader::text_document_fields::{
    list_field, parse_json, parse_toml, table_field, text_field,
};

const SOURCE_REPOSITORY_URL_LABELS: [&str; 4] = ["source", "sourcecode", "repository", "github"];
const LICENSE_WORD_TO_SPDX: [(&str, &str); 12] = [
    ("apache_1_1", "Apache-1.1"),
    ("apache_2_0", "Apache-2.0"),
    ("artistic_2", "Artistic-2.0"),
    ("bsd", "BSD-3-Clause"),
    ("freebsd", "BSD-2-Clause"),
    ("mit", "MIT"),
    ("mozilla_1_0", "MPL-1.0"),
    ("mozilla_1_1", "MPL-1.1"),
    ("openssl", "OpenSSL"),
    ("perl_5", "Artistic-1.0-Perl OR GPL-1.0-or-later"),
    ("qpl_1_0", "QPL-1.0"),
    ("zlib", "Zlib"),
];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageLicenseAuthorRepository {
    pub name: Option<String>,
    pub version: Option<String>,
    pub license: Option<String>,
    pub author: Option<String>,
    pub repository: Option<String>,
}

pub fn license_and_author_from_manifest(
    file_name: &str,
    bytes: &[u8],
) -> PackageLicenseAuthorRepository {
    let text = std::str::from_utf8(bytes).unwrap_or_default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match file_name.rsplit('/').next() {
        Some("Cargo.toml") => parse_toml(text).map(|manifest| read_cargo_toml(&manifest)),
        Some("META.json") => parse_json(text).map(|manifest| read_cpan_meta(&manifest)),
        Some("package.json") => parse_json(text).map(|manifest| read_package_json(&manifest)),
        Some("pyproject.toml") => parse_toml(text).map(|manifest| read_pyproject_toml(&manifest)),
        _ => return PackageLicenseAuthorRepository::default(),
    }
    .unwrap_or_default()
}

fn read_cargo_toml(manifest: &Value) -> PackageLicenseAuthorRepository {
    let package = manifest.get("package").or_else(|| manifest.get("project"));
    let package = package.unwrap_or(&Value::Null);
    let workspace = manifest.pointer("/workspace/package");
    let table_with = |name| {
        let from_workspace = package.get(name).and_then(|value| value.get("workspace"));
        match from_workspace.and_then(Value::as_bool) {
            Some(true) => workspace.unwrap_or(&Value::Null),
            _ => package,
        }
    };
    let field = |name| text_field(table_with(name), name).map(str::to_owned);
    let authors: Vec<&str> = list_field(table_with("authors"), "authors")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    PackageLicenseAuthorRepository {
        name: field("name"),
        version: field("version"),
        license: field("license"),
        author: (!authors.is_empty()).then(|| authors.join(", ")),
        repository: field("repository"),
    }
}

fn read_package_json(manifest: &Value) -> PackageLicenseAuthorRepository {
    let field = |name| text_field(manifest, name).map(str::to_owned);
    let repository = field("repository").or_else(|| {
        let repository = manifest.get("repository")?;
        text_field(repository, "url").map(str::to_owned)
    });
    PackageLicenseAuthorRepository {
        name: field("name"),
        version: field("version"),
        license: npm_license(manifest),
        author: field("author").or_else(|| format_author(manifest.get("author")?, "url")),
        repository: repository.map(|repository| repository_url_from_name(&repository)),
    }
}

fn read_cpan_meta(manifest: &Value) -> PackageLicenseAuthorRepository {
    let spec_version = manifest.pointer("/meta-spec/version");
    if !spec_version.is_some_and(|version| version == 2 || version == "2") {
        return PackageLicenseAuthorRepository::default();
    }
    let field = |name| text_field(manifest, name).map(str::to_owned);
    let license = match list_field(manifest, "license") {
        [Value::String(word)] => {
            let mut words = LICENSE_WORD_TO_SPDX.iter();
            words.find(|(known, _)| known == word)
        }
        _ => None,
    };
    let authors = list_field(manifest, "author").iter();
    let authors: Vec<&str> = authors.filter_map(Value::as_str).collect();
    let repository = manifest.pointer("/resources/repository");
    let address = |field| repository.and_then(|repository| text_field(repository, field));
    PackageLicenseAuthorRepository {
        name: field("name"),
        version: field("version"),
        license: license.map(|(_, license)| (*license).to_owned()),
        author: (!authors.is_empty()).then(|| authors.join(", ")),
        repository: address("web").or_else(|| address("url")).map(str::to_owned),
    }
}

fn read_pyproject_toml(manifest: &Value) -> PackageLicenseAuthorRepository {
    let project = manifest.get("project").unwrap_or(&Value::Null);
    let poetry = manifest.pointer("/tool/poetry").unwrap_or(&Value::Null);
    let field = |name| {
        let text = text_field(project, name).or_else(|| text_field(poetry, name));
        text.map(str::to_owned)
    };
    let license_table = || {
        let text = text_field(project.get("license")?, "text")?;
        (!text.contains('\n')).then(|| text.to_owned())
    };
    let authors: Vec<String> = [project, poetry]
        .into_iter()
        .flat_map(|table| list_field(table, "authors"))
        .filter_map(|author| {
            let text = author.as_str().map(str::to_owned);
            text.or_else(|| format_author(author, "url"))
        })
        .collect();
    PackageLicenseAuthorRepository {
        name: field("name"),
        version: field("version"),
        license: field("license").or_else(license_table),
        author: (!authors.is_empty()).then(|| authors.join(", ")),
        repository: repository_url(project).or_else(|| field("repository")),
    }
}

fn repository_url(project: &Value) -> Option<String> {
    let addresses = table_field(project, "urls").filter_map(|(label, address)| {
        let letters = label.chars().filter(char::is_ascii_alphanumeric);
        let label = letters.collect::<String>().to_ascii_lowercase();
        let is_repository = SOURCE_REPOSITORY_URL_LABELS.contains(&label.as_str());
        address.as_str().filter(|_| is_repository)
    });
    addresses.map(str::to_owned).next()
}

fn repository_url_from_name(repository: &str) -> String {
    let (host, path) = match repository.split_once(':') {
        Some(("github", path)) => ("github.com", path),
        Some(("gitlab", path)) => ("gitlab.com", path),
        Some(("bitbucket", path)) => ("bitbucket.org", path),
        Some(_) => return repository.to_owned(),
        None => ("github.com", repository),
    };
    if path.split('/').filter(|part| !part.is_empty()).count() == 2 {
        format!("https://{host}/{path}")
    } else {
        repository.to_owned()
    }
}
