/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod derivation;
mod folders;

pub use derivation::{hash_without_source_version, input_store_paths, with_post_hook};
pub use folders::{CompilerOutputCopy, RustOutputFolder};

pub const COMPILER_OUTPUT_MOUNT_PATH: &str = "/gradient-cache";

pub fn is_valid_folder_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

pub fn cargo_saved_output_script(folder: &str, incremental: bool) -> String {
    let incremental = if incremental { "1" } else { "" };
    format!(
        "compilerCacheFolder={folder}\ncompilerCacheIncremental={incremental}\n{}",
        include_str!("rust_setup.sh")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    const FILES: &[(&str, &str)] = &[
        ("Cargo.toml", "workspace"),
        ("a/Cargo.toml", "a"),
        ("a/src/lib.rs", "a"),
        ("b/Cargo.toml", "b"),
        ("b/src/lib.rs", "b"),
    ];

    struct Project {
        dir: tempfile::TempDir,
        source_root: String,
        environment: &'static str,
        incremental: bool,
        start: u64,
    }

    impl Project {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("cache")).unwrap();
            let start = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            Self {
                dir,
                source_root: "source".to_owned(),
                environment: "",
                incremental: false,
                start,
            }
        }

        fn path(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        fn unpack(&self, files: &[(&str, &str)]) {
            let _ = std::fs::remove_dir_all(self.path("build"));
            for (path, content) in files {
                let path = self.path("build/source").join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                match content.strip_prefix("-> ") {
                    Some(target) => std::os::unix::fs::symlink(target, &path).unwrap(),
                    None => std::fs::write(&path, content).unwrap(),
                }
            }
            let status = Command::new("find")
                .arg(self.path("build"))
                .args(["-exec", "touch", "-h", "-d", "@1", "{}", "+"])
                .status()
                .unwrap();
            assert!(status.success());
        }

        fn write(&self, path: &str) {
            let path = self.path(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "compiled").unwrap();
        }

        fn start_build(&self) -> String {
            let script = format!(
                "cargo() {{ :; }}\npreBuildHooks=() exitHooks=() failureHooks=()\n{}\n{}\n\
                 cd \"$NIX_BUILD_TOP\" && cd \"$sourceRoot\"\n\
                 for hook in \"${{preBuildHooks[@]}}\"; do \"$hook\"; done\n\
                 for hook in \"${{exitHooks[@]}}\"; do \"$hook\"; done\n\
                 echo \"hooks=${{#preBuildHooks[@]}} incremental=${{CARGO_INCREMENTAL:-}}\"",
                self.environment,
                cargo_saved_output_script(self.path("cache").to_str().unwrap(), self.incremental),
            );
            let output = Command::new("bash")
                .args(["-euc", &script])
                .env("NIX_BUILD_TOP", self.path("build"))
                .env("sourceRoot", &self.source_root)
                .env("CARGO_INCREMENTAL", "0")
                .env_remove("CARGO_TARGET_DIR")
                .output()
                .unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success() && errors.is_empty(), "{errors}");
            String::from_utf8(output.stdout).unwrap()
        }

        fn build(&self, files: &[(&str, &str)]) {
            self.unpack(files);
            self.start_build();
        }

        fn time(&self, path: &str) -> u64 {
            std::fs::metadata(self.path("build/source").join(path))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }

        fn is_new(&self, path: &str) -> bool {
            self.time(path) + 1 >= self.start
        }
    }

    fn with(files: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
        FILES
            .iter()
            .filter(|(path, _)| files.iter().all(|(other, _)| other != path))
            .chain(files)
            .copied()
            .collect()
    }

    #[test]
    fn folder_names_have_lowercase_letters_and_digits_only() {
        let longest = "a".repeat(64);
        for valid in ["a", "7", "main0123", &longest] {
            assert!(is_valid_folder_name(valid), "{valid}");
        }
        let too_long = "a".repeat(65);
        for invalid in ["", "../x", "a-b", "A", "a b", "\u{e4}", &too_long] {
            assert!(!is_valid_folder_name(invalid), "{invalid}");
        }
    }

    #[test]
    fn target_becomes_link_and_keeps_unpacked_files() {
        let project = Project::new();
        project.unpack(FILES);
        std::fs::create_dir(project.path("build/source/target")).unwrap();
        std::fs::write(project.path("build/source/target/x"), "dependency").unwrap();
        project.start_build();
        assert_eq!(
            std::fs::read_link(project.path("build/source/target")).unwrap(),
            project.path("cache/target")
        );
        assert_eq!(
            std::fs::read_to_string(project.path("cache/target/x")).unwrap(),
            "dependency"
        );
    }

    #[test]
    fn unchanged_source_keeps_times() {
        let project = Project::new();
        project.build(FILES);
        project.build(FILES);
        assert_eq!(project.time("a/src/lib.rs"), 1);
        assert_eq!(project.time("a/Cargo.toml"), 2);
    }

    #[test]
    fn changed_file_is_new() {
        let project = Project::new();
        project.build(FILES);
        project.build(&with(&[("a/src/lib.rs", "changed")]));
        assert!(project.is_new("a/src/lib.rs"));
        assert!(project.time("a/Cargo.toml") > project.time("a/src/lib.rs"));
        assert_eq!(project.time("b/src/lib.rs"), 1);
        assert_eq!(project.time("b/Cargo.toml"), 2);
    }

    #[test]
    fn reverted_file_is_new_again() {
        let project = Project::new();
        project.build(FILES);
        project.build(&with(&[("a/src/lib.rs", "changed")]));
        let last_build = std::fs::metadata(project.path("cache/build-end")).unwrap();
        project.build(FILES);
        assert!(project.is_new("a/src/lib.rs"));
        assert!(project.time("a/src/lib.rs") as i64 > last_build.mtime());
    }

    #[test]
    fn first_build_makes_cargo_toml_the_newest_file() {
        let project = Project::new();
        project.unpack(FILES);
        for (path, seconds) in [("a/src/lib.rs", 100), ("a/Cargo.toml", 50), ("a/src", 5000)] {
            std::fs::File::open(project.path("build/source").join(path))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        project.start_build();
        assert_eq!(project.time("a/src/lib.rs"), 100);
        assert_eq!(project.time("a/Cargo.toml"), 101);
        assert_eq!(project.time("b/Cargo.toml"), 2);
        assert_eq!(project.time("Cargo.toml"), 2);
    }

    #[test]
    fn deleted_file_touches_its_package() {
        let project = Project::new();
        project.build(&with(&[("a/src/extra.rs", "extra")]));
        project.build(FILES);
        assert!(project.is_new("a/Cargo.toml"));
        assert!(!project.is_new("a/src/lib.rs"));
        assert!(!project.is_new("b/Cargo.toml"));
    }

    #[test]
    fn new_file_touches_its_package() {
        let project = Project::new();
        project.build(FILES);
        project.build(&with(&[("a/src/extra.rs", "extra")]));
        assert!(project.is_new("a/src/extra.rs"));
        assert!(project.is_new("a/Cargo.toml"));
        assert!(!project.is_new("b/Cargo.toml"));
    }

    #[test]
    fn changed_file_is_newer_than_the_last_build() {
        let project = Project::new();
        project.build(FILES);
        let end = project.start + 1000;
        std::fs::File::open(project.path("cache/build-end"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(end))
            .unwrap();
        project.build(&with(&[("a/src/lib.rs", "changed")]));
        assert!(project.time("a/src/lib.rs") > end);
    }

    #[test]
    fn special_file_names() {
        let names = ["a/src/with space.rs", "a/src/back\\slash.rs", "a/src/ü.rs"];
        for changed in names {
            let project = Project::new();
            project.build(&with(&names.map(|name| (name, "same"))));
            project.build(&with(
                &names.map(|name| (name, if name == changed { "changed" } else { "same" })),
            ));
            for name in names {
                assert_eq!(project.is_new(name), name == changed, "{name}");
            }
        }
    }

    #[test]
    fn files_next_to_the_source_root() {
        let mut project = Project::new();
        project.source_root = "source/b".to_owned();
        project.build(&with(&[("docs/x.md", "text")]));
        project.build(&with(&[("docs/x.md", "changed")]));
        assert!(project.is_new("docs/x.md"));
        assert!(!project.is_new("b/src/lib.rs"));
    }

    #[test]
    fn source_root_with_other_spellings() {
        for absolute in [false, true] {
            let mut project = Project::new();
            project.source_root = match absolute {
                true => project.path("build/source/b").to_str().unwrap().to_owned(),
                false => "./source/b".to_owned(),
            };
            project.build(FILES);
            project.build(&with(&[("a/src/lib.rs", "changed")]));
            assert!(project.is_new("a/src/lib.rs"));
            assert!(!project.is_new("b/src/lib.rs"));
        }
    }

    #[test]
    fn second_source_folder() {
        let project = Project::new();
        project.build(&with(&[("../other/x.rs", "x"), ("../other/y.rs", "y")]));
        project.build(&with(&[
            ("../other/x.rs", "changed"),
            ("../other/y.rs", "y"),
        ]));
        assert!(project.is_new("../other/x.rs"));
        assert!(!project.is_new("../other/y.rs"));
    }

    #[test]
    fn git_folder() {
        let project = Project::new();
        project.build(&with(&[(".git/HEAD", "main"), (".git/config", "same")]));
        project.build(&with(&[(".git/HEAD", "other"), (".git/config", "same")]));
        assert!(project.is_new(".git/HEAD"));
        assert!(!project.is_new(".git/config"));
    }

    #[test]
    fn folder_is_new_when_its_names_change() {
        let project = Project::new();
        let two = with(&[("a/sql/1.sql", "one"), ("a/sql/2.sql", "two")]);
        project.build(&two);
        project.build(&two);
        assert!(!project.is_new("a/sql"));
        project.build(&with(&[("a/sql/1.sql", "changed"), ("a/sql/2.sql", "two")]));
        assert!(!project.is_new("a/sql"));
        project.build(&with(&[("a/sql/1.sql", "changed")]));
        assert!(project.is_new("a/sql"));
        assert!(!project.is_new("a/src"));
    }

    #[test]
    fn changed_link_deletes_the_saved_files() {
        let one = ("a/src/x.rs", "-> ../../x/1.rs");
        let changes: [(&[(&str, &str)], bool); 4] = [
            (&[one], false),
            (&[("a/src/x.rs", "-> ../../x/2.rs")], true),
            (&[("a/src/x.rs", "two")], true),
            (&[("a/src/x/mod.rs", "two")], true),
        ];
        for (change, deleted) in changes {
            let project = Project::new();
            let files = with(&[("x/1.rs", "one"), ("x/2.rs", "two")]);
            project.build(&[&files, &[one][..]].concat());
            project.write("cache/target/release/deps/a");
            project.build(&[&files, change].concat());
            let saved = project.path("cache/target/release/deps/a");
            assert_eq!(!saved.exists(), deleted, "{change:?}");
            assert!(project.path("cache/target").is_dir());
        }
    }

    #[test]
    fn finished_programs_of_the_last_build_are_deleted() {
        let project = Project::new();
        project.build(FILES);
        let kept = [
            "release/deps/app-1",
            "release/build/app-1/out/x",
            "release/.fingerprint/app-1/x",
            "x86/debug/.fingerprint/app-1/x",
            "x86/debug/incremental/x",
        ];
        let deleted = [
            "release/app",
            "release/libapp.so",
            "release-tmp/app",
            "x86/debug/app",
            "x86/debug-tmp/deps/app-1",
        ];
        for path in kept.iter().chain(&deleted) {
            project.write(&format!("cache/target/{path}"));
        }
        project.build(FILES);
        for path in kept {
            assert!(project.path("cache/target").join(path).exists(), "{path}");
        }
        for path in deleted {
            assert!(!project.path("cache/target").join(path).exists(), "{path}");
        }
    }

    #[test]
    fn build_scripts_of_the_project_run_again() {
        const LOCK: &str = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\
            dependencies = [\n \"a-sys\",\n]\n\n[[package]]\nname = \"a-sys\"\nversion = \"1.0.0\"\n\
            source = \"registry\"\n\n[[package]]\nname = \"b\"\nversion = \"1.0.0\"\n";
        const VENDORED_LOCK: &str = "[[package]]\nname = \"a-sys\"\nversion = \"1.0.0\"\n";
        let files = with(&[
            ("Cargo.lock", LOCK),
            ("../vendor/a-sys/Cargo.lock", VENDORED_LOCK),
            ("../vendor/a-sys/.cargo-checksum.json", "{}"),
        ]);
        let project = Project::new();
        project.build(&files);
        let kept = [
            "release/build/a-sys-0123456789abcdef/output",
            "release/build/a-sys-0123456789abcdef/out/x",
            "release/build/a-0123456789abcdef/build-script-build",
        ];
        let deleted = [
            "release/build/a-0123456789abcdef/output",
            "release/build/a-0123456789abcdef/out/x",
            "x86/debug/build/b-0123456789abcdef/output",
        ];
        for path in kept.iter().chain(&deleted) {
            project.write(&format!("cache/target/{path}"));
        }
        project.build(&files);
        for path in kept {
            assert!(project.path("cache/target").join(path).exists(), "{path}");
        }
        for path in deleted {
            assert!(!project.path("cache/target").join(path).exists(), "{path}");
        }
    }

    #[test]
    fn programs_of_another_user_are_copied() {
        let mut project = Project::new();
        project.build(FILES);
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(5);
        for (name, mode) in [("app-1", 0o755), ("app-1.d", 0o644)] {
            let path = format!("cache/target/debug/deps/{name}");
            project.write(&path);
            let file = std::fs::File::open(project.path(&path)).unwrap();
            file.set_modified(time).unwrap();
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let files =
            ["app-1", "app-1.d"].map(|name| project.path("cache/target/debug/deps").join(name));
        let read = || files.each_ref().map(|file| file.metadata().unwrap());
        let before = read();
        for (environment, copied) in [("", false), ("id() { echo 1; }", true)] {
            project.environment = environment;
            project.build(FILES);
            let after = read();
            assert_eq!(after[0].ino() != before[0].ino(), copied);
            assert_eq!(after[1].ino(), before[1].ino());
            assert_eq!(after[0].modified().unwrap(), time);
            assert_eq!(after[0].mode() & 0o111, 0o111);
        }
    }

    #[test]
    fn installed_target_folder_is_never_a_link() {
        let mut project = Project::new();
        project.environment = "installCargoArtifactsMode=use-symlink";
        project.unpack(FILES);
        std::fs::create_dir(project.path("build/source/target")).unwrap();
        project.start_build();
        assert!(!project.path("build/source/target").is_symlink());
    }

    #[test]
    fn incremental_only_when_asked() {
        let mut project = Project::new();
        project.unpack(FILES);
        assert_eq!(project.start_build(), "hooks=1 incremental=0\n");
        project.incremental = true;
        project.unpack(FILES);
        assert_eq!(project.start_build(), "hooks=1 incremental=1\n");
    }

    #[test]
    fn dependency_build_is_skipped() {
        let mut project = Project::new();
        project.environment = "CRANE_BUILD_DEPS_ONLY=1";
        project.unpack(FILES);
        std::fs::create_dir(project.path("build/source/target")).unwrap();
        project.start_build();
        assert!(!project.path("build/source/target").is_symlink());
    }

    #[test]
    fn only_a_build_that_uses_the_cache_deletes_the_untouched_file() {
        for (environment, untouched) in [
            ("", false),
            ("CRANE_BUILD_DEPS_ONLY=1", true),
            ("installCargoArtifactsMode=use-symlink", true),
        ] {
            let project = Project {
                environment,
                ..Project::new()
            };
            project.build(FILES);
            assert_eq!(
                project.path("cache/compile-cache-untouched").exists(),
                untouched,
                "{environment}"
            );
        }
    }

    #[test]
    fn a_build_without_its_dependency_files_uses_the_cache() {
        let project = Project {
            environment: "preBuildHooks+=(inheritCargoArtifacts) CRANE_BUILD_DEPS_ONLY=1",
            ..Project::new()
        };
        std::fs::create_dir(project.path("cache/target")).unwrap();
        project.build(FILES);
        assert!(!project.path("cache/compile-cache-untouched").exists());
    }

    #[test]
    fn no_mounted_folder_does_nothing() {
        let project = Project::new();
        std::fs::remove_dir(project.path("cache")).unwrap();
        project.unpack(FILES);
        assert_eq!(project.start_build(), "hooks=0 incremental=0\n");
    }
}
