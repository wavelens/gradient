/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde_json::Value;
use url::Url;

use crate::address::{
    clean_public_address, is_email_address, strip_secrets_from_address, strip_url_secrets,
};
use crate::model::{CreatorContact, LicenseOrCreatorSuggestion};

const REPOSITORY_HOSTS: [&str; 9] = [
    "bitbucket.org",
    "codeberg.org",
    "git.sr.ht",
    "gitea.com",
    "gitee.com",
    "github.com",
    "gitlab.com",
    "notabug.org",
    "sr.ht",
];
const HOSTS_WITH_OWNER_AND_REPOSITORY_IN_GO_PATHS: [&str; 3] =
    ["bitbucket.org", "codeberg.org", "github.com"];
const GO_MODULE_HOSTS: [&str; 36] = [
    "bazil.org",
    "buf.build",
    "cel.dev",
    "cloud.google.com",
    "connectrpc.com",
    "contrib.go.opencensus.io",
    "cuelang.org",
    "dario.cat",
    "filippo.io",
    "go.etcd.io",
    "go.mongodb.org",
    "go.opencensus.io",
    "go.opentelemetry.io",
    "go.starlark.net",
    "go.uber.org",
    "go.yaml.in",
    "go4.org",
    "golang.org",
    "gonum.org",
    "google.golang.org",
    "gorm.io",
    "gotest.tools",
    "gvisor.dev",
    "helm.sh",
    "honnef.co",
    "istio.io",
    "k8s.io",
    "knative.dev",
    "lukechampine.com",
    "modernc.org",
    "mvdan.cc",
    "oras.land",
    "rsc.io",
    "sigs.k8s.io",
    "tailscale.com",
    "zombiezen.com",
];
const PACKAGE_REGISTRY_HOSTS: [&str; 25] = [
    "api.nuget.org",
    "crates.io",
    "docs.rs",
    "files.pythonhosted.org",
    "gopkg.in",
    "index.crates.io",
    "lib.rs",
    "npm.pkg.github.com",
    "npmjs.com",
    "npmjs.org",
    "nuget.org",
    "packagist.org",
    "pkg.go.dev",
    "proxy.golang.org",
    "pypi.io",
    "pypi.org",
    "pypi.python.org",
    "registry.npmjs.org",
    "registry.yarnpkg.com",
    "repo.maven.apache.org",
    "repo.packagist.org",
    "repo1.maven.org",
    "rubygems.org",
    "static.crates.io",
    "sum.golang.org",
];

pub fn contact_from_answer(value: &Value) -> Option<CreatorContact> {
    if let Some(text) = value.as_str() {
        return parse_creator_contact(text);
    }
    let contact: CreatorContact = serde_json::from_value(value.clone()).ok()?;
    let parsed = parse_creator_contact(&contact.email_or_url)?;
    Some(CreatorContact {
        name: contact
            .name
            .map(|name| strip_secrets_from_address(&name))
            .or(parsed.name),
        email_or_url: parsed.email_or_url,
    })
}

pub fn registry_address_from_answer(value: &Value) -> Option<String> {
    let text = value.as_str().or_else(|| value["email_or_url"].as_str())?;
    let address = match text.split_once('<') {
        Some((_, rest)) => rest.split('>').next()?,
        None => text,
    };
    let url = clean_public_address(address.trim())?;
    let is_web_registry = has_http_or_https_prefix(&url) && is_package_registry_host(&url);
    is_web_registry
        .then(|| strip_url_secrets(address))
        .flatten()
}

pub(super) fn split_creator_contacts(authors: &str) -> impl Iterator<Item = &str> {
    let mut is_quoted = false;
    authors.split(move |character| {
        is_quoted ^= character == '"';
        character == ',' && !is_quoted
    })
}

pub(super) fn parse_creator_contact(text: &str) -> Option<CreatorContact> {
    let Some((name, rest)) = text.split_once('<') else {
        return Some(CreatorContact {
            name: None,
            email_or_url: public_contact_text(text)?,
        });
    };
    let name = name.trim().trim_matches(['"', '\'']);
    Some(CreatorContact {
        name: Some(strip_secrets_from_address(name)).filter(|name| !name.is_empty()),
        email_or_url: public_contact_text(rest.split('>').next()?)?,
    })
}

fn public_contact_text(text: &str) -> Option<String> {
    let text = text.trim();
    let text = text.strip_prefix("mailto:").unwrap_or(text);
    if is_email_address(text) {
        return Some(text.to_owned());
    }
    let url = clean_public_address(text)?;
    (has_http_or_https_prefix(&url) && !is_package_registry_host(&url))
        .then(|| strip_url_secrets(text))
        .flatten()
}

pub(super) fn creator_from_homepage(homepage: &str) -> Option<CreatorContact> {
    let url = clean_public_address(homepage)?;
    if is_source_repository_host(&normalized_url_host(&url)) {
        return repository_owner_address(homepage);
    }
    (has_http_or_https_prefix(&url) && !is_package_registry_host(&url)).then_some(CreatorContact {
        name: None,
        email_or_url: strip_url_secrets(homepage)?,
    })
}

pub(super) fn creator_from_download_address(address: &str) -> Option<CreatorContact> {
    let url = clean_public_address(address)?;
    let path: Vec<&str> = non_empty_path_parts(&url).collect();
    let email_or_url = match (normalized_url_host(&url).as_str(), path.as_slice()) {
        ("cpan.metacpan.org" | "cpan.org", ["authors", "id", _, _, author, _, ..]) => {
            format!("https://metacpan.org/author/{author}")
        }
        ("ftp.gnu.org" | "ftpmirror.gnu.org", ["gnu", project, release, ..])
        | ("ftpmirror.gnu.org", [project, release, ..])
            if is_project_release(project, release) =>
        {
            format!("https://www.gnu.org/software/{project}/")
        }
        _ => return None,
    };
    Some(CreatorContact {
        name: None,
        email_or_url,
    })
}

fn is_project_release(project: &str, release: &str) -> bool {
    let version = release.strip_prefix(project);
    let version = version.and_then(|rest| rest.strip_prefix("-"));
    version.is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
}

pub(super) fn is_go_module_host(module: &str) -> bool {
    let host = module.split('/').next().unwrap_or(module);
    GO_MODULE_HOSTS.contains(&host) || is_source_repository_host(host)
}

pub(super) fn repository_address_of_go_module(module: &str) -> Option<String> {
    let mut parts = module.split('/').filter(|part| !part.is_empty());
    let (host, owner, repository) = (parts.next()?, parts.next()?, parts.next()?);
    HOSTS_WITH_OWNER_AND_REPOSITORY_IN_GO_PATHS
        .contains(&host)
        .then(|| format!("https://{host}/{owner}/{repository}"))
}

pub(super) fn module_parent_path(module: &str) -> Option<&str> {
    let (mut parent, last) = module.rsplit_once('/')?;
    let is_major_version = (last.strip_prefix('v'))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit()));
    if is_major_version {
        parent = parent.rsplit_once('/')?.0;
    }
    (parent.split('/').filter(|part| !part.is_empty()).count() >= 3).then_some(parent)
}

pub(super) fn suggest_creator(
    contact: &CreatorContact,
    found_in: &str,
) -> LicenseOrCreatorSuggestion {
    LicenseOrCreatorSuggestion {
        value: contact.to_string(),
        found_in: found_in.to_owned(),
        confidence: None,
    }
}

pub fn repository_owner_and_path(address: &str) -> Option<(String, String)> {
    let owner = repository_owner_address(address)?;
    let url = clean_public_address(address)?;
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let repository = format!("{}{path}", normalized_url_host(&url));
    Some((owner.to_string(), repository))
}

pub(super) fn repository_owner_address(address: &str) -> Option<CreatorContact> {
    let url = clean_public_address(address)?;
    let host = normalized_url_host(&url);
    if is_package_registry_host(&url) || !is_source_repository_host(&host) {
        return None;
    }
    let owner = non_empty_path_parts(&url).next()?;
    Some(CreatorContact {
        name: Some(owner.to_owned()),
        email_or_url: format!("https://{host}/{owner}"),
    })
}

pub(super) fn github_owner_and_repo(address: &str) -> Option<(String, String)> {
    let url = clean_public_address(address)?;
    if normalized_url_host(&url) != "github.com" || is_package_registry_host(&url) {
        return None;
    }
    let mut segments = non_empty_path_parts(&url);
    let (owner, repository) = (segments.next()?, segments.next()?);
    let repository = repository
        .split_once('@')
        .map_or(repository, |(name, _commit)| name);
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    Some((owner.to_lowercase(), repository.to_lowercase()))
}

pub(super) fn is_package_registry_host(url: &Url) -> bool {
    let host = normalized_url_host(url);
    PACKAGE_REGISTRY_HOSTS.contains(&host.as_str())
        || url.scheme().starts_with("registry+")
        || url.scheme().starts_with("sparse+")
        || url.path().starts_with("/rust-lang/crates.io-index")
}

fn normalized_url_host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    match host {
        "codeload.github.com" | "raw.githubusercontent.com" => "github.com".to_owned(),
        host => host.to_owned(),
    }
}

fn is_source_repository_host(host: &str) -> bool {
    REPOSITORY_HOSTS.contains(&host) || host.starts_with("gitlab.")
}

fn has_http_or_https_prefix(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn non_empty_path_parts(url: &Url) -> impl Iterator<Item = &str> {
    url.path().split('/').filter(|segment| !segment.is_empty())
}
