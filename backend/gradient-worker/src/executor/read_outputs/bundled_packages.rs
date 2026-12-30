/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_sbom::{
    DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM, UNKNOWN_ECOSYSTEM, VENDORED_C_ECOSYSTEM,
    WEB_FILES_ECOSYSTEM, is_archive_file, is_non_product_folder, is_web_file,
};

pub(super) const ARCHIVE_MEMBER_MARK: &str = "!/";

const VENDOR_FOLDERS: [&str; 6] = [
    "_vendor",
    "_vendored",
    "vendor",
    "vendored",
    "vendored_packages",
    "vendors",
];

const THIRD_PARTY_FOLDERS: [&str; 11] = [
    "3rdparty",
    "bundled",
    "deps",
    "extern",
    "external",
    "externals",
    "submodules",
    "subprojects",
    "third-party",
    "third_party",
    "thirdparty",
];

const PACKAGE_FOLDERS: [(&str, &str); 6] = [
    ("/bower_components/", "npm"),
    ("/dist-packages/", "pypi"),
    ("/node_modules/", "npm"),
    ("/pkg/mod/", "golang"),
    ("/site-packages/", "pypi"),
    ("/.yarn/cache/", "npm"),
];

const PACKAGE_FILE_ENDINGS: [(&str, &str); 9] = [
    (".bundle.js", "npm"),
    (".crate", "cargo"),
    (".egg", "pypi"),
    (".gem", "gem"),
    (".jar", "maven"),
    (".min.js", "npm"),
    (".nupkg", "nuget"),
    (".phar", "composer"),
    (".whl", "pypi"),
];

const PACKAGE_MANIFEST_ENDINGS: [(&str, &str); 13] = [
    ("/build.pl", "cpan"),
    ("/cargo.toml", "cargo"),
    ("/composer.json", "composer"),
    (".gemspec", "gem"),
    ("/go.mod", "golang"),
    ("/makefile.pl", "cpan"),
    ("/meta.json", "cpan"),
    ("/package.json", "npm"),
    ("/pkg-info", "pypi"),
    ("/pom.xml", "maven"),
    ("/pyproject.toml", "pypi"),
    ("/setup.cfg", "pypi"),
    ("/setup.py", "pypi"),
];

const C_FILE_ENDINGS: [&str; 12] = [
    ".asm", ".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".hxx", ".inc", ".s", ".tcc",
];

const BUILD_AND_DOC_ENDINGS: [&str; 8] =
    [".ac", ".am", ".cmake", ".in", ".m4", ".md", ".mk", ".rst"];

const FILE_NAMES_WITHOUT_ENDING: [&str; 7] = [
    "cmakelists.txt",
    "copying",
    "kbuild",
    "kconfig",
    "license",
    "makefile",
    "readme",
];

fn has_ending(name: &str, endings: &[&str]) -> bool {
    endings.iter().any(|ending| name.ends_with(ending))
}

fn is_build_or_doc_file(name: &str) -> bool {
    FILE_NAMES_WITHOUT_ENDING.contains(&name) || has_ending(name, &BUILD_AND_DOC_ENDINGS)
}

fn ecosystem_from_archive_root_manifest(member: &str) -> Option<&'static str> {
    let path = format!("/{}", member.trim_start_matches("./"));
    let mut manifests = PACKAGE_MANIFEST_ENDINGS.iter();
    manifests
        .find(|(ending, _)| path.matches('/').count() <= 2 && path.ends_with(ending))
        .map(|(_, ecosystem)| *ecosystem)
}

pub(super) fn is_package_archive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let mut endings = PACKAGE_FILE_ENDINGS.iter();
    endings.any(|(ending, _)| !ending.ends_with(".js") && name.ends_with(ending))
}

pub(super) fn ecosystem_from_file_path(
    path: &str,
    is_from_other_package: bool,
) -> Option<&'static str> {
    let path = format!("/{}", path.to_ascii_lowercase());
    let (folders, name) = path.rsplit_once('/').filter(|(_, name)| !name.is_empty())?;
    let is_in = |wanted: &[&str]| folders.split('/').any(|folder| wanted.contains(&folder));
    let vendor_archives = ["cargo-vendor", "node_modules", "vendor"];
    let is_vendor_archive =
        is_archive_file(name) && vendor_archives.iter().any(|start| name.starts_with(start));
    let is_c_file = has_ending(name, &C_FILE_ENDINGS);
    if is_in(&VENDOR_FOLDERS) && !is_c_file && !is_build_or_doc_file(name) || is_vendor_archive {
        return Some(UNKNOWN_ECOSYSTEM);
    }
    if name == ".cargo-checksum.json" {
        return Some("cargo");
    }
    let manifests = if is_in(&THIRD_PARTY_FOLDERS) {
        &PACKAGE_MANIFEST_ENDINGS[..]
    } else {
        &[]
    };
    let mut in_folders = PACKAGE_FOLDERS.iter();
    let mut endings = PACKAGE_FILE_ENDINGS.iter().chain(manifests);
    let package = in_folders
        .find(|(folder, _)| path.contains(folder))
        .or_else(|| endings.find(|(ending, _)| path.ends_with(ending)))
        .map(|(_, ecosystem)| *ecosystem);
    let member = path
        .rsplit_once(ARCHIVE_MEMBER_MARK)
        .filter(|(archive, _)| is_from_other_package || *archive != "/")
        .map(|(_, member)| member)
        .or(is_from_other_package.then_some(&path[1..]));
    let is_from_others = member.is_some() || is_in(&VENDOR_FOLDERS) || is_in(&THIRD_PARTY_FOLDERS);
    package
        .or_else(|| ecosystem_from_archive_root_manifest(member?))
        .or_else(|| {
            let is_web_file = is_web_file(name);
            if is_non_product_folder(&path[1..]) {
                is_web_file.then_some(DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM)
            } else if is_c_file && is_from_others {
                Some(VENDORED_C_ECOSYSTEM)
            } else if name.contains(".wasm") {
                Some(UNKNOWN_ECOSYSTEM)
            } else {
                is_web_file.then_some(WEB_FILES_ECOSYSTEM)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_in_a_source_are_found_by_their_path() {
        for (path, ecosystem) in [
            ("app/node_modules/left-pad/index.js", Some("npm")),
            ("docs/_static/jquery.min.js", Some("npm")),
            ("ui/assets/index-BxYz12.js", Some("web-files")),
            ("web/dist/app.js", Some("web-files")),
            ("public/index.html.gz", Some("web-files")),
            ("public/app.js.br", Some("web-files")),
            ("public/app.wasm", Some("unknown")),
            ("docs/search.js", Some("web-files-of-docs-and-tests")),
            ("tests/page.html", Some("web-files-of-docs-and-tests")),
            ("wheels/six-1.0-py3-none-any.whl", Some("pypi")),
            ("vendor/modules.txt", Some("unknown")),
            (".cargo/vendor/serde/src/lib.rs", Some("unknown")),
            ("crates/serde/.cargo-checksum.json", Some("cargo")),
            ("go/pkg/mod/golang.org/x/net/a.go", Some("golang")),
            ("Third_Party/lib/go.mod", Some("golang")),
            ("external/perl/Text-Template-1.56/Makefile.PL", Some("cpan")),
            ("third-party/mruby/mruby.gemspec", Some("gem")),
            ("node_modules.tar.gz", Some("unknown")),
            ("package.json", None),
            ("go/go.mod", None),
            ("third_party/zlib/inflate.c", Some("c")),
            ("third_party/abseil-cpp/absl/base.cc", Some("c")),
            ("tests/third_party/googletest/main.cc", None),
            ("third_party/zlib/CMakeLists.txt", None),
            ("libs/left-pad-1.3.0.tgz!/package/package.json", Some("npm")),
            ("libs/app.tgz!/app-1.0/examples/a/package.json", None),
            ("libs/zlib.zip!/zlib-1.3/inflate.c", Some("c")),
            ("src/vendor.c", None),
            ("drivers/firmware/vendors/imx/imx-sm-bbm.c", Some("c")),
            ("drivers/firmware/vendors/imx/Kconfig", None),
            ("drivers/firmware/vendors/imx/", None),
            ("vendor/github.com/acme/tool/main.go", Some("unknown")),
            ("vendor/acme/LICENSE.txt", Some("unknown")),
            ("vendor/zlib-1.3.tar.gz", Some("unknown")),
        ] {
            assert_eq!(ecosystem_from_file_path(path, false), ecosystem, "{path}");
        }
    }
}
