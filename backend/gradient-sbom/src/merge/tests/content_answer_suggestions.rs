/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::UnreadLockFileReason::{NoReader, TooManyFiles};
use crate::{is_archive_file, is_non_product_folder};

const FOLDERS: &str = "folders for documentation, tests and CI";
const LOCK_FILE: &str =
    "the source and the build inputs, which bring no packages of this lock file";
const WINDOWS: &str = "Windows programs in the source of a package without a Windows program";
const STATIC: &str = "the build environment of the static program";

fn gateway() -> FactsBuilder {
    complete("gateway", "2.4.0")
}

fn suggested(package: FactsBuilder) -> Vec<(String, String)> {
    let bom = merge(&input_with(package));
    assert!(!bom.questions.is_empty());
    assert!(!bom.closure_known);
    let suggestions = bom.questions.iter().flat_map(|open| &open.suggestions);
    suggestions
        .map(|suggestion| (suggestion.value.clone(), suggestion.found_in.clone()))
        .collect()
}

fn not_delivered(folders: &str) -> Vec<(String, String)> {
    vec![(
        "no_other_packages".to_owned(),
        format!("{FOLDERS}: {folders}"),
    )]
}

fn unused_lock_file() -> Vec<(String, String)> {
    vec![("no_other_packages".to_owned(), LOCK_FILE.to_owned())]
}

fn without_third_party_code() -> FactsBuilder {
    gateway().change(|facts| {
        facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(&[]);
        facts.output_ecosystems = Some(BTreeSet::new());
        facts.build_input_names = Some(["cmake-4.1.2".to_owned()].into());
    })
}

impl FactsBuilder {
    fn lock_in_tools(self) -> Self {
        let lock_file = self.lock("src/tools/yarn.lock", "a", Err(NoReader));
        lock_file.in_subfolder()
    }
}

fn with_source_programs(paths: &[&str]) -> FactsBuilder {
    gateway().change(|facts| {
        facts.source_executables = paths.iter().map(|path| (*path).to_owned()).collect();
    })
}

#[test]
fn programs_only_in_test_and_documentation_folders_are_suggested_as_not_delivered() {
    let inside = [
        "src/Documentation/a",
        "src/lib/tests/b",
        "src/.github/c",
        "src/tests/deep/d",
    ];
    assert_eq!(
        suggested(with_source_programs(&inside)),
        not_delivered(".github, Documentation, tests")
    );
    for outside in [
        "src/vendor/tool",
        "src/sphinx/tool",
        "src/node_modules/latest/tool",
        "src/testing/tool",
        "out/tests/tool",
    ] {
        let paths = [&inside[..], &[outside]].concat();
        let suggestions = suggested(with_source_programs(&paths));
        let summed_up: Vec<_> = suggestions
            .iter()
            .filter(|(_, found_in)| found_in.contains("Documentation"))
            .collect();
        let is_asked_alone = outside == "src/testing/tool";
        assert_eq!(!summed_up.is_empty(), is_asked_alone, "{outside}");
    }
}

#[test]
fn programs_get_no_suggestion_when_the_package_is_built_in_their_folder() {
    let built_in = |folders: Option<&str>| {
        let package = with_source_programs(&["src/examples/app/tool"]);
        suggested(package.change(|facts| facts.build_folders = folders.map(Into::into)))
    };
    for inside in ["source/examples/app", "docs", "source/server\nexamples"] {
        assert_eq!(built_in(Some(inside)), [], "{inside}");
    }
    assert_eq!(built_in(None), []);
    assert_eq!(built_in(Some("source/server")), not_delivered("examples"));
}

#[test]
fn windows_programs_in_the_source_share_one_question_with_a_suggestion() {
    let with_programs = |windows: &[&str], linux: &[&str], file: PackageFile| {
        let sources: Vec<&str> = [windows, linux].concat();
        let sources = sources.iter().filter(|path| path.starts_with("src/"));
        let sources: Vec<&str> = sources.copied().collect();
        let package = with_source_programs(&sources).change(|facts| {
            facts.windows_program_paths = windows.iter().map(|path| (*path).to_owned()).collect();
        });
        let bom = merge(&input_with(package.files([file])));
        let questions = bom.questions.iter().map(|open| {
            let suggestions = open.suggestions.iter();
            let suggestions = suggestions.map(|suggestion| suggestion.found_in.clone());
            (open.question.clone().unwrap(), suggestions.collect())
        });
        questions.collect::<Vec<(String, Vec<String>)>>()
    };
    let library = || compiled("lib/libgateway.so", "GCC 15");
    let remaining = || crate::REMAINING_SOURCE_SUBFOLDER_FILES.to_owned();
    let windows = ["src/bin/redirect.dll", "src/bin/minject.exe"];
    let evidence = || vec![WINDOWS.to_owned()];
    assert_eq!(
        with_programs(&windows, &[], library()),
        [(remaining(), evidence())]
    );
    assert_eq!(
        with_programs(&windows, &["src/bin/tool"], library()),
        [
            ("src/bin/tool".to_owned(), vec![]),
            (remaining(), evidence())
        ]
    );
    assert_eq!(
        with_programs(&windows, &["src/tests/tool"], library()),
        [(remaining(), vec![format!("{FOLDERS}: tests; {WINDOWS}")])]
    );
    assert_eq!(
        with_programs(&windows, &["src/vendor/tool"], library()),
        [(remaining(), vec![])]
    );
    let delivered = [&windows[..], &["out/share/setup"]].concat();
    let questions = with_programs(&delivered, &[], program("share/setup"));
    assert_eq!(questions.len(), 2);
    assert!(questions.iter().all(|(_, found_in)| found_in.is_empty()));
    let in_archive = with_programs(&windows, &[], archive("share/setup.zip"));
    let in_archive: Vec<_> = in_archive
        .iter()
        .filter(|open| open.0 == remaining())
        .collect();
    assert_eq!(in_archive, [&(remaining(), vec![])]);
}

#[test]
fn a_shortened_list_of_programs_gets_no_suggestion() {
    let paths: Vec<String> = (0..201).map(|i| format!("src/tests/{i:03}")).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    assert_eq!(suggested(with_source_programs(&paths)), []);
    assert_eq!(suggested(with_source_programs(&paths[1..])).len(), 1);
}

#[test]
fn a_lock_file_whose_packages_the_build_could_not_get_is_suggested_as_not_delivered() {
    let list = || Ok(listed([entry("ring", "0.17.8")]));
    for read in [Err(NoReader), Err(TooManyFiles), list()] {
        let package = without_third_party_code().lock("src/tools/Cargo.lock", "a", read);
        assert_eq!(suggested(package.in_subfolder()), unused_lock_file());
    }
    let unknown = without_third_party_code().lock("src/go/MODULE.bazel.lock", "a", Err(NoReader));
    assert_eq!(suggested(unknown), unused_lock_file());
    let libraries = without_third_party_code().files([archive("lib/libgateway.a")]);
    assert_eq!(suggested(libraries.lock_in_tools()), unused_lock_file());
}

#[test]
fn a_lock_file_gets_no_suggestion_while_a_fact_about_the_build_is_unknown() {
    let changes: [fn(&mut DerivationFacts); 11] = [
        |facts| facts.main_and_additional_ecosystems_by_source = None,
        |facts| facts.recipe_folder_entry_names = None,
        |facts| facts.download_and_result_names = None,
        |facts| facts.output_ecosystems = None,
        |facts| facts.build_input_names = None,
        |facts| facts.build_folders = None,
        |facts| facts.drv_path = None,
        |facts| facts.unreadable = true,
        |facts| facts.read_stopped_at_size_limit = true,
        |facts| facts.skipped_files = vec!["out/share/data.bin".into()],
        |facts| facts.source_attributes.clear(),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let package = without_third_party_code().lock_in_tools().change(change);
        let mut input = input_with(package);
        input.lock_packages[0].0.program_drv_path = input.derivations[0].drv_path.clone();
        let bom = merge(&input);
        let suggestions = bom.questions.iter().flat_map(|open| &open.suggestions);
        assert_eq!(suggestions.count(), 0, "{index}");
    }
}

#[test]
fn a_lock_file_gets_no_suggestion_when_the_source_brings_packages_along() {
    let with_packages_of = |ecosystems: &[&str], path: &str| {
        let package = without_third_party_code().change(|facts| {
            facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(ecosystems);
        });
        suggested(package.lock(path, "a", Err(NoReader)).in_subfolder())
    };
    assert_eq!(with_packages_of(&["npm"], "src/web/yarn.lock"), []);
    assert_eq!(with_packages_of(&["unknown"], "src/web/yarn.lock"), []);
    assert_eq!(
        with_packages_of(&["cpan"], "src/external/perl/MODULES.txt"),
        []
    );
    assert_eq!(
        with_packages_of(&["cargo", "cpan"], "src/web/yarn.lock"),
        unused_lock_file()
    );
}

#[test]
fn second_download_in_srcs_is_bundled_third_party_code_but_lock_file_source_is_not() {
    let with_lock_in = |attribute: &str, library_ecosystem: &str| {
        let package = without_third_party_code().change(|facts| {
            let sources = [("srcs.0", "app.tar.gz"), ("srcs.1", "zlib-1.3.tar.gz")];
            let attributes = sources.map(|(name, file)| (name.to_owned(), store_path(file)));
            facts.source_attributes = attributes.into();
            let sets = sources.map(|(name, _)| {
                let sets = SourceEcosystemSets {
                    main_source_ecosystems: BTreeSet::new(),
                    other_source_ecosystems: [library_ecosystem.to_owned()].into(),
                };
                (name.to_owned(), sets)
            });
            facts.main_and_additional_ecosystems_by_source = Some(sets.into());
        });
        let path = format!("{attribute}/tools/MODULE.bazel.lock");
        suggested(package.lock(&path, "a", Err(NoReader)).in_subfolder())
    };
    assert_eq!(with_lock_in("srcs.0", "c"), []);
    assert_eq!(with_lock_in("srcs.1", "c"), []);
    let one_source = without_third_party_code().change(|facts| {
        let sources = facts.main_and_additional_ecosystems_by_source.as_mut();
        let source = sources.and_then(|sources| sources.get_mut("src")).unwrap();
        source.other_source_ecosystems = ["c".to_owned()].into();
    });
    let lock_file = one_source.lock("src/tools/MODULE.bazel.lock", "a", Err(NoReader));
    assert_eq!(suggested(lock_file.in_subfolder()), unused_lock_file());
}

#[test]
fn web_files_and_vendored_c_code_stop_the_suggestion_of_fitting_lock_files_only() {
    let with = |source: &str, delivered: &str, path: &str| {
        let package = without_third_party_code().change(|facts| {
            let source: Vec<&str> = source.split(' ').collect();
            facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(&source);
            let delivered = delivered.split(' ').map(str::to_owned);
            facts.output_ecosystems = Some(delivered.collect());
        });
        !suggested(package.lock(path, "a", Err(NoReader)).in_subfolder()).is_empty()
    };
    let doc = "web-files-of-docs-and-tests";
    for (source, delivered, path, is_suggested) in [
        ("web-files", "cpan", "src/web/yarn.lock", false),
        ("web-files", "cpan", "src/web/Cargo.lock", true),
        ("cpan", "web-files", "src/web/yarn.lock", false),
        ("cpan", "unknown", "src/web/Cargo.lock", false),
        (doc, "cpan", "src/web/yarn.lock", true),
        ("cpan", doc, "src/web/yarn.lock", false),
        ("c", "cpan", "src/web/yarn.lock", true),
        ("c", "cpan", "src/web/MODULE.bazel.lock", false),
    ] {
        let case = format!("{source} {delivered} {path}");
        assert_eq!(with(source, delivered, path), is_suggested, "{case}");
    }
}

#[test]
fn a_windows_program_gets_no_suggestion_when_a_delivered_file_may_contain_it() {
    let with = |may_contain: bool| {
        let package = with_source_programs(&["src/bin/setup.exe"]).change(|facts| {
            facts.windows_program_paths = ["src/bin/setup.exe".to_owned()].into();
            facts.may_contain_windows_program = may_contain;
        });
        suggested(package.files([compiled("bin/gateway", "GCC 15")]))
    };
    assert_eq!(with(true), []);
    let expected = ("no_other_packages".to_owned(), WINDOWS.to_owned());
    assert_eq!(with(false), [expected]);
}

#[test]
fn a_lock_file_gets_no_suggestion_when_the_build_can_get_its_packages() {
    let none: [Vec<(String, String)>; 7] = Default::default();
    let changes: [fn(&mut DerivationFacts); 7] = [
        |facts| {
            let modules = store_path("gateway-modules");
            facts.source_attributes.insert("goModules".into(), modules);
        },
        |facts| {
            let archive = "acme-web-3.1.tgz".to_owned();
            facts.download_and_result_names = Some([archive].into());
        },
        |facts| {
            let modules = "gateway-ui-1.0-npm-deps".to_owned();
            facts.second_level_build_input_names = [modules].into();
        },
        |facts| {
            let modules = "gateway-node_modules".to_owned();
            facts.build_input_names = Some([modules].into());
        },
        |facts| facts.is_fixed_output = true,
        |facts| facts.source_in_repository = true,
        |facts| facts.build_folders = Some("source/tools".into()),
    ];
    let suggestions = changes.map(|change| {
        let package = without_third_party_code().lock_in_tools();
        suggested(package.change(change))
    });
    assert_eq!(suggestions, none);
    let with_harmless_inputs = without_third_party_code().change(|facts| {
        let patch = "fix-build.patch?full_index=1".to_owned();
        facts.download_and_result_names = Some([patch].into());
        facts.recipe_folder_entry_names = Some(["default-builder.sh".to_owned()].into());
        facts.second_level_build_input_names = ["librsvg-2.61-vendor".to_owned()].into();
    });
    let suggestions = suggested(with_harmless_inputs.lock_in_tools());
    assert_eq!(suggestions, unused_lock_file());
}

#[test]
fn a_script_is_harmless_only_in_the_recipe_folder_and_a_patch_is_harmless_in_both_forms() {
    for (name, lock_file, in_recipe, as_download) in [
        ("fix.patch?full_index=1", "src/tools/yarn.lock", true, true),
        ("gateway.tar.gz.asc", "src/tools/yarn.lock", true, true),
        ("Miniconda3.sh", "src/tools/yarn.lock", true, false),
        ("unpack.bash", "src/tools/yarn.lock", true, false),
        ("gateway.conf", "src/tools/yarn.lock", true, false),
        ("configure.pl", "src/tools/yarn.lock", true, false),
        ("man.xsl", "src/tools/yarn.lock", true, false),
        ("sitecustomize.py", "src/tools/yarn.lock", true, false),
        ("sitecustomize.py", "src/tools/poetry.lock", false, false),
        ("sitecustomize.py", "src/tools/acme.lock", false, false),
        ("bundle.js", "src/tools/yarn.lock", false, false),
        ("prebuilt-ui", "src/tools/yarn.lock", false, false),
    ] {
        let has_suggestion = |change: &dyn Fn(&mut DerivationFacts)| {
            let package = without_third_party_code().change(change);
            let read = Ok(listed([entry("left-pad", "1.3.0")]));
            !suggested(package.lock(lock_file, "a", read).in_subfolder()).is_empty()
        };
        let names = || Some([name.to_owned()].into());
        let found = has_suggestion(&|facts| facts.recipe_folder_entry_names = names());
        assert_eq!(found, in_recipe, "{name} in the recipe folder {lock_file}");
        let found = has_suggestion(&|facts| facts.download_and_result_names = names());
        assert_eq!(found, as_download, "{name} as a download {lock_file}");
    }
}

#[test]
fn an_archive_is_known_by_its_ending() {
    for path in [
        "a.ZIP",
        "b/c-1.0.tar.gz",
        "d.tgz",
        "e.tbz",
        "f.cpio",
        "g.tar.Z",
        "h.war",
        "i.apk",
    ] {
        assert!(is_archive_file(path), "{path}");
    }
    for path in ["a.gz", "zip", "tar/a.c"] {
        assert!(!is_archive_file(path), "{path}");
    }
}

#[test]
fn a_folder_of_downloaded_packages_among_the_inputs_stops_the_suggestion() {
    for (name, as_input, as_input_of_input) in [
        ("offline", false, false),
        ("gateway-1.0-npm-deps", false, false),
        ("gateway-node_modules", false, false),
        ("gateway-vendor", false, true),
        ("gateway-deps", false, false),
        ("python-runtime-deps-check-hook.sh", true, true),
        ("cmake-4.1.2", true, true),
    ] {
        let has_suggestion = |change: &dyn Fn(&mut DerivationFacts)| {
            let package = without_third_party_code().change(change).lock_in_tools();
            !suggested(package).is_empty()
        };
        let input = has_suggestion(&|facts| {
            facts.build_input_names = Some([name.to_owned()].into());
        });
        assert_eq!(input, as_input, "{name}");
        let input_of_input = has_suggestion(&|facts| {
            facts.second_level_build_input_names = [name.to_owned()].into();
        });
        assert_eq!(input_of_input, as_input_of_input, "{name} of an input");
    }
}

#[test]
fn a_lock_file_gets_no_suggestion_when_the_package_is_built_in_or_below_its_folder() {
    let built_in = |folders: &str, path: &str| {
        let package = without_third_party_code().change(|facts| {
            facts.build_folders = Some(folders.into());
        });
        suggested(package.lock(path, "a", Err(TooManyFiles)).in_subfolder())
    };
    for folders in [
        "source/examples/app",
        "examples/app",
        "./examples/app/server",
        "source/lib\nexamples/app",
    ] {
        assert_eq!(
            built_in(folders, "src/examples/app/yarn.lock"),
            [],
            "{folders}"
        );
    }
    assert_eq!(built_in("source/server", "src/yarn.lock"), []);
    assert_eq!(built_in("", "src/yarn.lock"), unused_lock_file());
    assert_eq!(
        built_in("source/server", "src/examples/app/yarn.lock"),
        unused_lock_file()
    );
}

#[test]
fn a_python_list_gets_no_suggestion_when_one_of_its_packages_is_a_nix_package() {
    let listing = |read, input: &str| {
        let package = without_third_party_code().change(|facts| {
            facts.build_input_names = Some([input.to_owned()].into());
        });
        let package = package.lock("src/tools/requirements.txt", "a", read);
        suggested(package.in_subfolder())
    };
    let listed = || {
        Ok(listed([
            entry("Jinja2", "3.1"),
            entry("ruamel.yaml", "0.18"),
        ]))
    };
    for input in [
        "python3.13-jinja2-3.1.6",
        "python3.13-ruamel-yaml-0.18.14",
        "python3-3.13.9-env",
        "jinja2-3.1.6",
    ] {
        assert_eq!(listing(listed(), input), [], "{input}");
    }
    assert_eq!(listing(listed(), "python3-3.13.9"), unused_lock_file());
    assert_eq!(listing(Err(TooManyFiles), "cmake-4.1.2"), []);

    let shipped = complete("python3.13-jinja2", "3.1.6");
    let gateway = without_third_party_code().uses(&[&shipped]);
    let gateway = gateway.lock("src/tools/requirements.txt", "a", listed());
    let bom = merge(&input_of([gateway.in_subfolder(), shipped]));
    let suggestions = bom.questions.iter().flat_map(|open| &open.suggestions);
    assert_eq!(suggestions.count(), 0);
}

#[test]
fn a_lock_file_gets_no_suggestion_when_the_package_delivers_files_of_its_language() {
    let delivering = |file: PackageFile, path: &str| {
        let package = without_third_party_code().files([file]);
        let package = package.lock(path, "a", Err(TooManyFiles)).in_subfolder();
        let bom = merge(&input_with(package));
        let mut suggestions = bom.questions.iter().flat_map(|open| &open.suggestions);
        suggestions.any(|suggestion| suggestion.value == "no_other_packages")
    };
    for (file, path) in [
        (program("share/doc/search.js"), "src/web/yarn.lock"),
        (program("share/editor.wasm"), "src/web/yarn.lock"),
        (compiled("bin/gateway", "rustc 1.90"), "src/web/Cargo.lock"),
        (compiled("bin/gateway", "go1.25"), "src/web/go.sum"),
        (archive("share/web.zip"), "src/web/yarn.lock"),
        (program("lib/setup.rb"), "src/web/Gemfile.lock"),
        (program("lib/setup.rb"), "src/web/MODULE.bazel.lock"),
    ] {
        assert!(!delivering(file, path), "{path}");
    }
    let file = compiled("bin/gateway", "GCC 15");
    assert!(delivering(file, "src/web/yarn.lock"));
}

#[test]
fn a_lock_file_in_a_documentation_test_or_example_folder_of_the_source_is_suggested_as_not_delivered_only_when_the_delivered_files_hold_no_package_of_its_language_whatever_the_build_inputs_are()
 {
    let of_file = |path: &str, delivered: Option<&[&str]>| {
        let package = without_third_party_code().change(|facts| {
            let inputs = ["python3.14-sphinx-9.1.0", "python3.14-alabaster-1.0.0"];
            facts.build_input_names = Some(inputs.map(str::to_owned).into());
            facts.output_ecosystems =
                delivered.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
        });
        let list = Ok(listed([entry("sphinx", "9.1.0")]));
        let bom = merge(&input_with(package.lock(path, "a", list).in_subfolder()));
        let asked = bom.questions.iter().find(|open| {
            let question = open.question.as_deref();
            question.is_some_and(|question| question.ends_with(path))
        });
        let suggestions = asked.expect("the lock file is asked").suggestions.iter();
        suggestions
            .map(|found| (found.value.clone(), found.found_in.clone()))
            .collect::<Vec<_>>()
    };
    let documentation = "src!/btrfs-progs-v7.3/Documentation/requirements.txt";
    for (path, folder) in [
        (documentation, "Documentation"),
        ("src/python/tests/requirements.txt", "tests"),
        ("src/examples/server/requirements.txt", "examples"),
    ] {
        assert_eq!(of_file(path, Some(&[])), not_delivered(folder), "{path}");
        let other_language = of_file(path, Some(&["npm", "web-files"]));
        assert_eq!(other_language, not_delivered(folder), "{path}");
        for delivered in [Some(&["pypi"][..]), Some(&["unknown"]), None] {
            assert_eq!(of_file(path, delivered), [], "{path} {delivered:?}");
        }
    }
    let unknown_language = "src!/jq-1.8.2/docs/Pipfile.lock";
    assert_eq!(of_file(unknown_language, Some(&[])), not_delivered("docs"));
    assert_eq!(of_file(unknown_language, Some(&["npm"])), []);
    let outside = "src!/btrfs-progs-v7.3/libbtrfsutil/requirements.txt";
    assert_eq!(of_file(outside, Some(&[])), []);

    let mut package = without_third_party_code().change(|facts| {
        facts.build_input_names = Some(["python3.14-sphinx-9.1.0".to_owned()].into());
    });
    for path in ["src/docs/requirements.txt", "src/tests/requirements.txt"] {
        package = package.lock(path, path, Err(TooManyFiles)).in_subfolder();
    }
    assert_eq!(suggested(package), not_delivered("docs, tests"));
}

fn in_doc_folder(path: &str, change: impl Fn(&mut DerivationFacts)) -> Vec<(String, String)> {
    let package = without_third_party_code().change(|facts| {
        facts.recipe_folder_entry_names = Some(["index.html".to_owned()].into());
    });
    suggested(
        package
            .change(change)
            .lock(path, "a", Err(NoReader))
            .in_subfolder(),
    )
}

#[test]
fn a_lock_file_in_a_documentation_folder_gets_no_suggestion_when_its_packages_enter_the_build() {
    let entering: [fn(&mut DerivationFacts); 4] = [
        |facts| {
            let modules = store_path("gateway-2.4.0-npm-deps");
            facts.source_attributes.insert("npmDeps".into(), modules);
        },
        |facts| {
            facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(&["npm"]);
        },
        |facts| {
            let modules = "gateway-docs-npm-deps".to_owned();
            facts.build_input_names = Some([modules].into());
        },
        |facts| {
            let modules = "gateway-docs-node_modules".to_owned();
            facts.second_level_build_input_names = [modules].into();
        },
    ];
    for (index, change) in entering.into_iter().enumerate() {
        assert_eq!(
            in_doc_folder("src/docs/package-lock.json", change),
            [],
            "{index}"
        );
    }
    let harmless: [fn(&mut DerivationFacts); 3] = [
        |facts| facts.build_input_names = None,
        |facts| facts.main_and_additional_ecosystems_by_source = None,
        |facts| {
            facts.build_input_names = Some(["python3.14-sphinx-9.1.0".to_owned()].into());
            facts.second_level_build_input_names = ["librsvg-2.61-vendor".to_owned()].into();
        },
    ];
    for (index, change) in harmless.into_iter().enumerate() {
        assert_eq!(
            in_doc_folder("src/docs/package-lock.json", change),
            not_delivered("docs"),
            "{index}"
        );
    }
}

#[test]
fn a_rust_or_go_lock_file_in_an_example_folder_needs_programs_of_a_known_other_language() {
    let c_program = || compiled("bin/gateway", "GCC 15");
    for lock_file in [
        "src/examples/server/Cargo.lock",
        "src/examples/server/go.sum",
    ] {
        let delivering = |file: PackageFile| {
            in_doc_folder(lock_file, |facts| {
                facts.files = vec![file.clone()];
                let modules = store_path("gateway-web-npm-deps");
                facts.source_attributes.insert("npmDeps".into(), modules);
            })
        };
        assert_eq!(delivering(archive("lib/libserver.a")), [], "{lock_file}");
        assert_eq!(delivering(program("bin/server")), [], "{lock_file}");
        assert_eq!(
            delivering(c_program()),
            not_delivered("examples"),
            "{lock_file}"
        );
    }
}

#[test]
fn a_lock_file_in_an_example_folder_gets_no_suggestion_when_the_package_is_built_in_such_a_folder()
{
    let built_in = |folders: Option<&str>| {
        in_doc_folder("src/examples/server/yarn.lock", |facts| {
            facts.build_folders = folders.map(Into::into);
        })
    };
    for folders in [Some("source/examples"), Some("source/lib\ntests"), None] {
        assert_eq!(built_in(folders), [], "{folders:?}");
    }
    assert_eq!(built_in(Some("source/lib")), not_delivered("examples"));
}

#[test]
fn the_top_folder_of_an_archive_is_no_documentation_folder() {
    for (path, folder) in [
        ("src!/docs/web/yarn.lock", None),
        ("src/web.tar.gz!/docs/web/yarn.lock", None),
        ("src!/docs/tests/yarn.lock", Some("tests")),
        ("src/tests/web.tar.gz!/web/yarn.lock", Some("tests")),
        ("src/docs/web/yarn.lock", Some("docs")),
    ] {
        let expected = folder.map(not_delivered).unwrap_or_default();
        assert_eq!(in_doc_folder(path, |_| {}), expected, "{path}");
    }
}

#[test]
fn the_top_folder_of_an_archive_belongs_to_the_product() {
    for (path, expected) in [
        ("src!/docs/web/yarn.lock", false),
        ("src/web.tar.gz!/docs/web/yarn.lock", false),
        ("src!/docs/example/yarn.lock", true),
        ("src/docs/web/yarn.lock", true),
        ("docs/web/yarn.lock", true),
    ] {
        assert_eq!(is_non_product_folder(path), expected, "{path}");
    }
}

#[test]
fn a_list_of_remaining_files_needs_evidence_for_every_file() {
    let with = |ecosystems: &[&str], program: &str| {
        let package = without_third_party_code().change(|facts| {
            facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(ecosystems);
            facts.source_executables = [program.to_owned()].into();
        });
        let package = package.lock("src/web/yarn.lock", "a", Err(TooManyFiles));
        suggested(package.in_subfolder())
    };
    let both = format!("{LOCK_FILE}; {FOLDERS}: tests");
    let expected = [("no_other_packages".to_owned(), both)];
    assert_eq!(with(&[], "src/tests/tool"), expected);
    assert_eq!(with(&["npm"], "src/tests/tool"), []);
    assert_eq!(with(&[], "src/vendor/tool"), []);
}

#[test]
fn a_package_built_from_the_own_repository_may_deliver_its_documentation() {
    let own =
        with_source_programs(&["src/docs/tool"]).change(|facts| facts.source_in_repository = true);
    assert_eq!(suggested(own), []);
}

#[test]
fn a_static_program_gets_the_libraries_of_its_build_environment() {
    let with_file = |path: &str, linked: &[&str]| {
        let file = PackageFile {
            static_binary: true,
            ..program(path)
        };
        suggested(gateway().files([file]).change(|facts| {
            facts.static_packages = ["glibc-2.42", "gcc-15.2.0"]
                .map(|name| format!("/nix/store/0123456789abcdef0123456789abcdef-{name}"))
                .into();
            facts.linked_libraries = linked.iter().map(|name| (*name).into()).collect();
        }))
    };
    let list = json!({"libraries": ["gcc-15.2.0", "glibc-2.42"]}).to_string();
    for path in ["bin/gateway", "libexec/tools/helper", ""] {
        assert_eq!(
            with_file(path, &[]),
            [(list.clone(), STATIC.to_owned())],
            "{path}"
        );
    }
    assert_eq!(with_file("lib/grub/i386-pc/kernel.img", &[]), []);
    assert_eq!(with_file("bin/gateway", &["zlib"]), []);
}

#[test]
fn a_package_with_the_c_library_itself_gets_no_suggestion_for_its_static_programs() {
    let static_program = PackageFile {
        static_binary: true,
        ..program("bin/ldconfig")
    };
    for library in ["lib/libc.so.6", "lib/libc.a"] {
        let files = [static_program.clone(), program(library)];
        let glibc = gateway().files(files).change(|facts| {
            let bootstrap = "/nix/store/0123456789abcdef0123456789abcdef-bootstrap-glibc";
            facts.static_packages = vec![bootstrap.into()];
        });
        assert_eq!(suggested(glibc), [], "{library}");
    }
}
