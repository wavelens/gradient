/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod derivation;
mod folders;

pub use derivation::{hash_without_source_version, input_store_paths, with_post_hook};
pub use folders::RustOutputFolder;

pub const COMPILER_OUTPUT_MOUNT_PATH: &str = "/gradient-cache";

pub struct IncrementalBuild {
    pub output_folder: RustOutputFolder,
    pub incremental: bool,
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
        source_root: &'static str,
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
                source_root: "source",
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
                std::fs::write(&path, content).unwrap();
                std::fs::File::open(&path)
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
                    .unwrap();
            }
        }

        fn start_build(&self) -> String {
            let script = format!(
                "cargo() {{ :; }}\npreBuildHooks=() exitHooks=() failureHooks=()\n{}\n{}\n\
                 cd \"$NIX_BUILD_TOP/$sourceRoot\"\n\
                 for hook in \"${{preBuildHooks[@]}}\"; do \"$hook\"; done\n\
                 echo \"hooks=${{#preBuildHooks[@]}} incremental=${{CARGO_INCREMENTAL:-}}\"",
                self.environment,
                cargo_saved_output_script(self.path("cache").to_str().unwrap(), self.incremental),
            );
            let output = Command::new("bash")
                .args(["-euc", &script])
                .env("NIX_BUILD_TOP", self.path("build"))
                .env("sourceRoot", self.source_root)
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
        project.build(FILES);
        assert!(project.is_new("a/src/lib.rs"));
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
        project.source_root = "source/b";
        project.build(&with(&[("docs/x.md", "text")]));
        project.build(&with(&[("docs/x.md", "changed")]));
        assert!(project.is_new("docs/x.md"));
        assert!(!project.is_new("b/src/lib.rs"));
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
    fn no_mounted_folder_does_nothing() {
        let project = Project::new();
        std::fs::remove_dir(project.path("cache")).unwrap();
        project.unpack(FILES);
        assert_eq!(project.start_build(), "hooks=0 incremental=0\n");
    }
}
