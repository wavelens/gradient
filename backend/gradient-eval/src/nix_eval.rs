/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::ffi::OsString;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use nix_bindings::flake::{FetchersSettings, FlakeSettings, LockedFlake};
use nix_bindings::{Context, EvalState, EvalStateBuilder, Store};

pub use nix_bindings::FetchHook;

pub type RealiseHook =
    Box<dyn Fn(&[String], &[String]) -> std::result::Result<(), String> + Send + Sync>;

pub(crate) type CurrentAttrPath = Arc<Mutex<Vec<String>>>;

pub type FlakeLockCheckFn =
    fn(lock_file: &serde_json::Value, flake_dir: Option<&str>) -> std::result::Result<(), String>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EvalMode {
    #[default]
    PureEvalOn,
    FetchUnlockedTarball,
}

pub struct NixEvaluator {
    ctx: Arc<Context>,
    store: Arc<Store>,
    flake_settings: Arc<FlakeSettings>,
    fetch_settings: FetchersSettings,
    state: EvalState,
    nix_computed_flake_lock_check: Option<FlakeLockCheckFn>,
    current_attr_path: CurrentAttrPath,
}

const FETCH_REQUEST: &str = r#"json:
  let
    request = builtins.fromJSON json;
    fetch = builtins.getAttr request.builtin { inherit (builtins) fetchTree fetchTarball fetchurl; };
    isGitTree = request.builtin == "fetchTree" && (request.args.type or null) == "git";
    fetched = fetch (if isGitTree then { shallow = false; } // request.args else request.args);
    locked = builtins.intersectAttrs { narHash = null; rev = null; revCount = null; lastModified = null; } fetched;
  in
  builtins.toJSON (
    if request.builtin == "fetchTree"
    then { storePath = fetched.outPath; attrs = request.args // locked; }
    else { storePath = fetched; }
  )"#;

pub struct StatsReader<'ev>(&'ev EvalState);

// SAFETY: `stats_with` reads only atomic counters and `GC_get_heap_usage_safe`, so a reader may run beside the evaluating thread.
unsafe impl Send for StatsReader<'_> {}

impl StatsReader<'_> {
    pub fn read(&self, ctx: &Context) -> Result<nix_bindings::EvalStats> {
        Ok(self.0.stats_with(ctx)?)
    }
}

#[cfg(target_os = "linux")]
fn ensure_store_writable() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let store = c"/nix/store".as_ptr();
        if libc::geteuid() != 0 {
            return;
        }
        let mut vfs: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(store, &mut vfs) != 0 || (vfs.f_flag & libc::ST_RDONLY) == 0 {
            return;
        }
        if libc::unshare(libc::CLONE_NEWNS) != 0 {
            return;
        }
        libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        );
        let flags = [
            (libc::ST_NODEV, libc::MS_NODEV),
            (libc::ST_NOSUID, libc::MS_NOSUID),
            (libc::ST_NOEXEC, libc::MS_NOEXEC),
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
            (libc::ST_RELATIME, libc::MS_RELATIME),
        ]
        .into_iter()
        .fold(libc::MS_REMOUNT | libc::MS_BIND, |acc, (st, ms)| {
            if (vfs.f_flag & st) != 0 {
                acc | ms
            } else {
                acc
            }
        });
        libc::mount(
            std::ptr::null(),
            store,
            std::ptr::null(),
            flags,
            std::ptr::null(),
        );
    });
}

#[cfg(not(target_os = "linux"))]
fn ensure_store_writable() {}

impl NixEvaluator {
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(
        eval_mode: EvalMode,
        realise_hook: Option<RealiseHook>,
        fetch_hook: Option<FetchHook>,
        nix_computed_flake_lock_check: Option<FlakeLockCheckFn>,
        derivation_directory: Option<&str>,
    ) -> Result<Self> {
        ensure_store_writable();
        let ctx = Arc::new(Context::new().context("nix context init")?);
        ctx.set_setting("show-trace", "true")?;
        ctx.set_setting("builders", "")?;
        ctx.set_setting("substitute", "false")?;

        let store = Arc::new(Store::open(&ctx, None).context("nix store open")?);
        let flake_settings = Arc::new(FlakeSettings::new(&ctx)?);
        let fetch_settings = FetchersSettings::new(&ctx)?;

        let mut builder = EvalStateBuilder::new(&store)?
            .with_flake_settings(&flake_settings)?
            .set_setting("eval-cache", "true")?
            .set_setting(
                "pure-eval",
                match eval_mode {
                    EvalMode::PureEvalOn => "true",
                    EvalMode::FetchUnlockedTarball => "false",
                },
            )?;
        if let Some(directory) = derivation_directory {
            builder = builder.set_setting("derivation-directory", directory)?;
        }
        let current_attr_path = CurrentAttrPath::default();
        if let Some(hook) = realise_hook {
            let attr_path = Arc::clone(&current_attr_path);
            builder = builder.set_realise_hook(Box::new(move |derived_paths| {
                let attribute_path = attr_path
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                hook(derived_paths, &attribute_path)
            }))?;
        }
        if let Some(hook) = fetch_hook {
            builder = builder.set_fetch_hook(hook)?;
        }
        let state = builder.build().context("nix eval state build")?;

        Ok(NixEvaluator {
            ctx,
            store,
            flake_settings,
            fetch_settings,
            state,
            nix_computed_flake_lock_check,
            current_attr_path,
        })
    }

    pub fn set_restrict_eval_and_allowed_uris(
        &self,
        allowed_uris: Option<&[String]>,
    ) -> Result<()> {
        let Some(allowed_uris) = allowed_uris else {
            return Ok(());
        };
        self.state
            .set_evaluator_setting("allowed-uris", &allowed_uris.join(" "))?;
        self.state.set_evaluator_setting("restrict-eval", "true")?;
        Ok(())
    }

    pub fn stats(&self) -> Result<nix_bindings::EvalStats> {
        self.state
            .stats()
            .map_err(|e| anyhow::anyhow!("eval stats: {e}"))
    }

    pub fn stats_reader(&self) -> StatsReader<'_> {
        StatsReader(&self.state)
    }

    pub fn fetch_tree(
        &self,
        request: &str,
        git_subprocess_environment: &[(String, String)],
    ) -> Result<String> {
        self.ctx.set_log_format("internal-json")?;
        let _restore = NixFetchEnvironmentVariablesGuard::set(git_subprocess_environment);
        let fetched = self.answer_fetch(request);
        self.ctx.set_log_format("raw-with-logs")?;
        fetched
    }

    fn answer_fetch(&self, request: &str) -> Result<String> {
        let fetch = self.state.eval_from_string(FETCH_REQUEST, "/")?;
        let json = self.state.make_string(request)?;
        Ok(fetch.call(&json)?.as_string()?)
    }

    pub fn walker(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
    ) -> Result<crate::flake_walk::FlakeWalker<'_>> {
        let locked = self
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(flake_ref, overrides)?;
        crate::flake_walk::FlakeWalker::open(
            &self.ctx,
            &self.flake_settings,
            &self.state,
            locked,
            &self.current_attr_path,
        )
    }

    pub fn fingerprint(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
    ) -> Result<Option<String>> {
        let locked = self
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(flake_ref, overrides)?;
        Ok(locked.fingerprint(&self.store, &self.fetch_settings)?)
    }

    pub fn compute_flake_lock(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
        updated_inputs: &[String],
    ) -> Result<String> {
        let exported = self
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(flake_ref, overrides)?
            .export_json()?;
        let input_names = serde_json::to_string(updated_inputs)?;
        let revision_urls = self
            .state
            .eval_from_string(
                crate::flake_walk::LOCKED_INPUT_REVISION_URLS_NIX_EXPRESSION,
                "/",
            )?
            .call(&self.state.make_string(&exported)?)?
            .call(&self.state.make_string(&input_names)?)?
            .as_string()?;
        let mut all_overrides = overrides.to_vec();
        all_overrides.extend(serde_json::from_str::<Vec<(String, String)>>(
            &revision_urls,
        )?);

        let exported: serde_json::Value = serde_json::from_str(
            &self
                .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(
                    flake_ref,
                    &all_overrides,
                )?
                .export_json()?,
        )?;
        Ok(exported["lockFile"].to_string())
    }

    fn lock_flake_with_overrides_and_run_flake_lock_allowlist_check(
        &self,
        flake_ref: &str,
        overrides: &[(String, String)],
    ) -> Result<LockedFlake> {
        let locked = crate::flake_walk::lock_flake(
            &self.ctx,
            &self.fetch_settings,
            &self.flake_settings,
            &self.state,
            flake_ref,
            overrides,
        )?;
        if let Some(check) = self.nix_computed_flake_lock_check {
            crate::flake_walk::reject_flake_lock_with_disallowed_input(&locked, flake_ref, check)?;
        }
        Ok(locked)
    }
}

struct NixFetchEnvironmentVariablesGuard(Vec<(String, Option<OsString>)>);

impl NixFetchEnvironmentVariablesGuard {
    #[expect(
        clippy::disallowed_methods,
        reason = "Nix fetchers run git as a subprocess and git processes read config from the environment of this process"
    )]
    fn set(variables: &[(String, String)]) -> Self {
        let previous = variables
            .iter()
            .map(|(name, value)| {
                let previous = std::env::var_os(name);
                // SAFETY (set and remove): the stats ticker never reads the environment and nix's curl thread
                // reads proxy variables only inside a transfer, which starts and ends within this fetch.
                unsafe { std::env::set_var(name, value) };
                (name.clone(), previous)
            })
            .collect();
        Self(previous)
    }
}

impl Drop for NixFetchEnvironmentVariablesGuard {
    #[expect(
        clippy::disallowed_methods,
        reason = "Nix fetchers run git as a subprocess and git processes read config from the environment of this process"
    )]
    fn drop(&mut self) {
        for (name, previous) in self.0.drain(..).rev() {
            match previous {
                Some(value) => unsafe { std::env::set_var(&name, value) },
                None => unsafe { std::env::remove_var(&name) },
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn refuse_absolute_path_nodes(
        lock_file: &serde_json::Value,
        _: Option<&str>,
    ) -> std::result::Result<(), String> {
        let absolute = lock_file["nodes"]
            .as_object()
            .into_iter()
            .flat_map(|nodes| nodes.values())
            .filter_map(|node| node["locked"]["path"].as_str())
            .find(|path| path.starts_with('/'));
        match absolute {
            Some(path) => Err(format!("absolute path input {path}")),
            None => Ok(()),
        }
    }

    #[test]
    fn flake_ref_to_string_renders_locked_git_scp_like_and_remote_mercurial_urls_with_scheme_from_allowed_remote_scheme_list_for_restrict_eval_allowed_uris()
     {
        let ev = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let exported = serde_json::json!({
            "lockFile": { "nodes": {
                "root": { "inputs": { "scp": "scp", "hgs": "hgs", "hgssh": "hgssh" } },
                "scp": { "locked": { "type": "git", "url": "git@github.com:o/r", "rev": "1111111111111111111111111111111111111111" } },
                "hgs": { "locked": { "type": "hg", "url": "https://hg.example.com/r", "rev": "1111111111111111111111111111111111111111" } },
                "hgssh": { "locked": { "type": "hg", "url": "ssh://hg@hg.example.com/r", "rev": "1111111111111111111111111111111111111111" } },
            } }
        });
        let urls = ev
            .state
            .eval_from_string(
                crate::flake_walk::LOCKED_INPUT_FETCH_URLS_NIX_EXPRESSION,
                "/",
            )
            .unwrap()
            .call(&ev.state.make_string(&exported.to_string()).unwrap())
            .unwrap()
            .as_string()
            .unwrap();
        let mut urls: Vec<&str> = urls.split_whitespace().collect();
        urls.sort();

        assert_eq!(
            urls,
            vec![
                "git+ssh://git@github.com/o/r?rev=1111111111111111111111111111111111111111&shallow=1",
                "hg+https://hg.example.com/r?rev=1111111111111111111111111111111111111111",
                "hg+ssh://hg@hg.example.com/r?rev=1111111111111111111111111111111111111111",
            ]
        );
    }

    pub(crate) fn nix_output(args: &[&str], path: &std::path::Path) -> String {
        let output = std::process::Command::new("nix")
            .args(["--extra-experimental-features", "nix-command"])
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub(crate) fn eval_cache_path(fingerprint: &str) -> std::path::PathBuf {
        #[expect(
            clippy::disallowed_methods,
            reason = "These variables also let Nix find the cache directory."
        )]
        let cache_home = std::env::var_os("XDG_CACHE_HOME").map_or_else(
            || std::path::Path::new(&std::env::var_os("HOME").unwrap()).join(".cache"),
            Into::into,
        );
        cache_home.join(format!("nix/eval-cache-v6/{fingerprint}.sqlite"))
    }

    #[test]
    fn writes_drv_to_directory_not_store() {
        let flake = tempfile::tempdir().unwrap();
        std::fs::write(
            flake.path().join("flake.nix"),
            format!(
                r#"{{
                  outputs = _: let
                    drv = name: derivation {{ inherit name; system = "x86_64-linux"; builder = "/bin/sh"; seed = "{}"; }};
                  in {{
                    packages.own = drv "own";
                    apps.own = {{ type = "app"; program = builtins.replaceStrings [ builtins.storeDir ] [ "/nix/store" ] "${{drv "program"}}/bin/x"; meta.gradient.cpus = 1; }};
                  }};
                }}"#,
                flake.path().display()
            ),
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let evaluator = NixEvaluator::new(
            EvalMode::PureEvalOn,
            None,
            None,
            None,
            directory.path().to_str(),
        )
        .unwrap();
        let store = evaluator
            .state
            .eval_from_string("builtins.storeDir", "/")
            .unwrap()
            .as_string()
            .unwrap();
        let walker = evaluator
            .walker(&format!("path:{}", flake.path().display()), &[])
            .unwrap();

        for attr in ["packages.own", "apps.own"] {
            let drv_path = walker.resolve(attr, None).unwrap().drv_path;
            let file_name = std::path::Path::new(&drv_path).file_name().unwrap();
            let is_in_store = std::path::Path::new(&store).join(file_name).exists();
            let is_in_directory = directory.path().join(file_name).exists();
            assert_eq!((is_in_store, is_in_directory), (false, true), "{drv_path}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reopening_store_keeps_shm_lock() {
        use std::os::unix::fs::MetadataExt as _;

        let root = tempfile::tempdir().unwrap();
        let store_uri = format!("local?root={}", root.path().display());
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let _first = Store::open(&evaluator.ctx, Some(&store_uri)).unwrap();
        let _second = Store::open(&evaluator.ctx, Some(&store_uri)).unwrap();

        let shm_file = root.path().join("nix/var/nix/db/db.sqlite-shm");
        let inode = std::fs::metadata(shm_file).unwrap().ino();
        let process_id = format!(" {} ", std::process::id());
        let locks = std::fs::read_to_string("/proc/locks").unwrap();
        assert!(
            locks
                .lines()
                .any(|lock| lock.contains(&process_id)
                    && lock.ends_with(&format!(":{inode} 128 128"))),
            "SQLite connections hold a shared lock at byte 128 of the `-shm` file while open. Another process can truncate the file without that lock. SIGBUS is then fatal to the process."
        );
    }

    #[test]
    fn repeated_resolves_match_fresh_flake() {
        let flake = tempfile::tempdir().unwrap();
        let input = tempfile::tempdir().unwrap();
        std::fs::write(input.path().join("name"), "override").unwrap();
        std::fs::write(
            flake.path().join("flake.nix"),
            format!(
                r#"{{
                  inputs.name = {{ url = "path:./."; flake = false; }};
                  outputs = {{ name, ... }}: let
                    drv = suffix: derivation {{
                      name = builtins.readFile "${{name}}/name" + suffix;
                      system = "x86_64-linux"; builder = "/bin/sh"; seed = "{}";
                    }};
                    set = {{ a = drv "a"; b = drv "b"; "c.d" = drv "c.d"; throws = throw "broken member"; text = "text"; }};
                  in {{
                    packages = {{ inherit set; again = set; "with.dot" = set; throws = throw "broken set"; }};
                  }};
                }}"#,
                flake.path().display()
            ),
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let evaluator = NixEvaluator::new(
            EvalMode::PureEvalOn,
            None,
            None,
            None,
            directory.path().to_str(),
        )
        .unwrap();
        let open = || {
            let overrides = [(
                "name".to_owned(),
                format!("path:{}", input.path().display()),
            )];
            evaluator
                .walker(&format!("path:{}", flake.path().display()), &overrides)
                .unwrap()
        };
        let resolve = |walker: &crate::flake_walk::FlakeWalker<'_>, attr: &str| {
            walker
                .resolve(attr, None)
                .map(|resolved| resolved.drv_path)
                .map_err(|error| format!("{error:#}"))
        };
        let attrs = [
            "packages.set.a",
            "packages.set.missing",
            "packages.set.b",
            "packages.set.throws",
            "packages.set.\"c.d\"",
            "packages.set.throws",
            "packages.set.text.a",
            "packages.set",
            "packages.\"with.dot\".a",
            "packages.throws.a",
            "packages.throws.b",
            "packages.again.a",
            "missing.set.a",
            "packages",
            "packages.set.a",
        ];

        let walker = open();
        let in_a_row = attrs.map(|attr| resolve(&walker, attr));
        drop(walker);
        let fresh = attrs.map(|attr| resolve(&open(), attr));

        assert_eq!(in_a_row, fresh);
        let resolved = in_a_row.iter().filter(|result| result.is_ok()).count();
        assert_eq!(resolved, 6, "{in_a_row:#?}");
        assert!(in_a_row[0].as_ref().unwrap().ends_with("-overridea.drv"));
    }

    #[test]
    fn evaluator_with_fetch_hook_refuses_host_files_before_nix_hashes_them() {
        let dir = std::env::temp_dir().join(format!("gradient-eval-host-{}", std::process::id()));
        let flake = dir.join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let host_file = dir.join("host-file");
        std::fs::write(&host_file, "host content").unwrap();
        let wrong_hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA%3D";
        let host_url = format!("path:{}?narHash={wrong_hash}", host_file.display());
        std::fs::write(
            flake.join("flake.nix"),
            format!(
                r#"{{ inputs.s = {{ url = "{host_url}"; flake = false; }}; outputs = {{ s, ... }}: {{ }}; }}"#
            ),
        )
        .unwrap();
        let flake_hash = nix_output(&["hash", "path"], &flake)
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");
        let stored_flake = nix_output(&["store", "add-path", "--name", "source"], &flake);
        std::fs::remove_dir_all(&flake).unwrap();
        let hook: FetchHook = Box::new(|_| Err("The fetch hook received a request.".to_owned()));
        let evaluator =
            NixEvaluator::new(EvalMode::PureEvalOn, None, Some(hook), None, None).unwrap();

        let root = evaluator
            .walker(&format!("path:{stored_flake}"), &[])
            .map(drop)
            .expect_err("refused");
        let get_flake = |url: &str| {
            evaluator
                .state
                .eval_from_string(&format!("builtins.getFlake \"{url}\""), "/")
                .expect_err("refused")
        };
        let direct = get_flake(&host_url);
        let nested = get_flake(&format!("path:{stored_flake}?narHash={flake_hash}"));
        std::fs::remove_dir_all(&dir).unwrap();

        for error in [
            format!("{root:#}"),
            format!("{direct:#}"),
            format!("{nested:#}"),
        ] {
            assert!(
                error.contains("The path is not inside a valid path of the Nix store."),
                "{error}"
            );
            assert!(!error.contains("hash mismatch"), "{error}");
        }
    }

    #[test]
    fn an_exec_app_takes_sops_files_of_its_own_flake_only() {
        let dir = std::env::temp_dir().join(format!("gradient-eval-sops-{}", std::process::id()));
        let (flake, other) = (dir.join("flake"), dir.join("other"));
        for source in [&flake, &other] {
            std::fs::create_dir_all(source.join("nix")).unwrap();
            std::fs::write(source.join("nix/a.yaml"), "a: ENC[x]").unwrap();
        }
        let hash = nix_output(&["hash", "path"], &other)
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");
        let other = nix_output(&["store", "add-path", "--name", "source"], &other);
        std::fs::write(
            flake.join("nix/flake.nix"),
            format!(
                r#"{{
                  inputs.other = {{ url = "path:{other}?narHash={hash}"; flake = false; }};
                  outputs = {{ other, ... }}: let
                    program = derivation {{ name = "x"; system = "x86_64-linux"; builder = "/bin/sh"; }};
                    app = file: {{ type = "app"; program = builtins.replaceStrings [ builtins.storeDir ] [ "/nix/store" ] "${{program}}/bin/x"; meta.gradient.sops = [ file ]; }};
                  in {{
                    apps.own = app ./a.yaml;
                    apps.other = app (/. + builtins.unsafeDiscardStringContext "${{other}}/nix/a.yaml");
                  }};
                }}"#
            ),
        )
        .unwrap();
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();

        let walker = evaluator
            .walker(&format!("path:{}?dir=nix", flake.display()), &[])
            .unwrap();
        let own = walker.resolve("apps.own", None);
        let foreign = walker.resolve("apps.other", None);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(own.unwrap().exec.unwrap().sops[0].path, "nix/a.yaml");
        let error = format!("{:#}", foreign.unwrap_err());
        assert!(error.contains("is not in the repository"), "{error}");
    }

    #[test]
    fn a_flake_nix_only_path_input_naming_a_host_file_is_readable_without_the_lock_check_and_refused_with_the_allowlist_check()
     {
        let dir = std::env::temp_dir().join(format!("gradient-eval-lock-{}", std::process::id()));
        let flake = dir.join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let host_file = dir.join("host-file");
        std::fs::write(&host_file, "host content").unwrap();
        let nar_hash = std::process::Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command",
                "hash",
                "path",
            ])
            .arg(&host_file)
            .output()
            .unwrap();
        let nar_hash = String::from_utf8(nar_hash.stdout).unwrap();
        let write_flake = |url: String| {
            std::fs::write(
                flake.join("flake.nix"),
                format!(
                    r#"{{ inputs.s = {{ url = "{url}"; flake = false; }}; outputs = {{ s, ... }}: {{ }}; }}"#
                ),
            )
            .unwrap();
        };
        let flake_ref = format!("path:{}", flake.display());
        let unchecked = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let checked = NixEvaluator::new(
            EvalMode::PureEvalOn,
            None,
            None,
            Some(refuse_absolute_path_nodes),
            None,
        )
        .unwrap();

        write_flake(format!("path:{}", host_file.display()));
        let unlocked = unchecked
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(&flake_ref, &[])
            .err()
            .expect("Nix refuses to lock an unlocked input in pure mode");
        assert!(
            format!("{unlocked:#}").contains("cannot update unlocked flake input"),
            "{unlocked:#}"
        );

        write_flake(format!(
            "path:{}?narHash={}",
            host_file.display(),
            nar_hash.trim().replace('+', "%2B").replace('=', "%3D")
        ));
        let locked = unchecked
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(&flake_ref, &[])
            .unwrap();
        assert!(
            locked
                .export_json()
                .unwrap()
                .contains(&*host_file.to_string_lossy())
        );
        let err = checked.walker(&flake_ref, &[]).err().expect("refused");
        assert!(
            format!("{err:#}").contains("disallowed input: absolute path input"),
            "{err:#}"
        );

        std::fs::write(
            flake.join("flake.lock"),
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        )
        .unwrap();
        let stale = checked.walker(&flake_ref, &[]).err().expect("refused");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            format!("{stale:#}").contains("disallowed input: absolute path input"),
            "{stale:#}"
        );
    }

    #[test]
    fn compute_flake_lock_adds_nested_inputs_of_an_updated_input_and_keeps_other_locks() {
        let dir = std::env::temp_dir().join(format!("gradient-eval-nested-{}", std::process::id()));
        let source_url = |name: &str| format!("https://example.invalid/{name}.tar.gz");
        let add_source = |name: &str, flake_nix: String| {
            let source = dir.join(name);
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("flake.nix"), flake_nix).unwrap();
            let hash = nix_output(&["hash", "path"], &source);
            let path = nix_output(&["store", "add-path", "--name", "source"], &source);
            (path, hash)
        };
        let leaf = add_source("leaf", "{ outputs = _: { }; }".into());
        let updated = add_source(
            "updated",
            format!(
                r#"{{ inputs.leaf.url = "{}"; outputs = _: {{ }}; }}"#,
                source_url("leaf")
            ),
        );
        let node = |name: &str, hash: &str| {
            serde_json::json!({
                "locked": {
                    "lastModified": 1, "narHash": hash, "type": "tarball", "url": source_url(name),
                },
                "original": { "type": "tarball", "url": source_url(name) },
            })
        };
        let committed = serde_json::json!({
            "nodes": {
                "kept": node("kept", "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
                "root": { "inputs": { "kept": "kept", "updated": "updated" } },
                "updated": node("updated", &updated.1),
            },
            "root": "root",
            "version": 7,
        });
        let flake = dir.join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        std::fs::write(flake.join("flake.lock"), committed.to_string()).unwrap();
        std::fs::write(
            flake.join("flake.nix"),
            format!(
                r#"{{ inputs.updated.url = "{}"; inputs.kept.url = "{}"; outputs = _: {{ }}; }}"#,
                source_url("updated"),
                source_url("kept")
            ),
        )
        .unwrap();
        let flake = nix_output(&["store", "add-path", "--name", "source"], &flake);
        let sources = [
            (source_url("leaf"), leaf.clone()),
            (source_url("updated"), updated),
        ];
        let hook: FetchHook = Box::new(move |request| {
            let request: serde_json::Value = serde_json::from_str(request).unwrap();
            let mut attrs = request["args"].clone();
            let (_, (path, hash)) = sources
                .iter()
                .find(|(url, _)| attrs["url"] == url.as_str())
                .ok_or_else(|| format!("unexpected fetch {request}"))?;
            attrs["narHash"] = hash.as_str().into();
            attrs["lastModified"] = 1.into();
            Ok(serde_json::json!({ "storePath": path, "attrs": attrs }).to_string())
        });
        let evaluator =
            NixEvaluator::new(EvalMode::PureEvalOn, None, Some(hook), None, None).unwrap();

        let computed =
            evaluator.compute_flake_lock(&format!("path:{flake}"), &[], &["updated".to_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();

        let computed: serde_json::Value = serde_json::from_str(&computed.unwrap()).unwrap();
        let mut expected = committed;
        expected["nodes"]["leaf"] = node("leaf", &leaf.1);
        expected["nodes"]["updated"]["inputs"] = serde_json::json!({ "leaf": "leaf" });
        assert_eq!(computed, expected);
    }

    #[test]
    fn an_exec_app_setting_with_a_store_path_is_refused_by_name() {
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();
        let read_app = |config: &str| {
            let app = format!(
                r#"({}) {{ program = "/bin/check"; meta.gradient = {{ cpus = 2; env.CONFIG = {config}; }}; }}"#,
                crate::exec_app::EXEC_APP_EXPR
            );
            evaluator
                .state
                .eval_from_string(&app, "/")
                .unwrap()
                .as_string()
                .unwrap()
        };

        let with_store_path = read_app(r#"builtins.toFile "config" "x""#);
        let plain = read_app(r#""x""#);

        assert!(
            with_store_path.contains(r#"setting \"env\" references a store path"#),
            "{with_store_path}"
        );
        assert!(plain.contains(r#""CONFIG":"x""#), "{plain}");
    }

    #[test]
    fn an_evaluation_never_writes_a_missing_flake_lock_entry_to_the_source() {
        let flake = std::env::temp_dir().join(format!(
            "gradient-eval-unwritten-lock-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(flake.join("sub")).unwrap();
        std::fs::write(flake.join("sub/file"), "content").unwrap();
        std::fs::write(
            flake.join("flake.nix"),
            r#"{ inputs.s = { url = "path:./sub"; flake = false; }; outputs = { s, ... }: { }; }"#,
        )
        .unwrap();
        let evaluator = NixEvaluator::new(EvalMode::PureEvalOn, None, None, None, None).unwrap();

        let lock = evaluator
            .lock_flake_with_overrides_and_run_flake_lock_allowlist_check(
                &format!("path:{}", flake.display()),
                &[],
            )
            .and_then(|locked| locked.export_json().map_err(Into::into));
        let is_lock_written = flake.join("flake.lock").exists();
        std::fs::remove_dir_all(&flake).unwrap();

        assert!(lock.unwrap().contains("./sub"));
        assert!(!is_lock_written);
    }

    #[test]
    fn cached_attribute_runs_no_import() {
        let directory = tempfile::tempdir().unwrap();
        let (flake, imported) = (directory.path().join("flake"), directory.path().join("ifd"));
        std::fs::create_dir(&flake).unwrap();
        std::fs::write(&imported, format!("\"{}\"", flake.display())).unwrap();
        let hash = nix_output(&["hash", "path"], &imported);
        nix_output(&["store", "add-path", "--name", "ifd"], &imported);
        std::fs::write(
            flake.join("flake.nix"),
            format!(
                r#"{{
                  outputs = _: let
                    drv = attrs: derivation ({{ system = "x86_64-linux"; builder = "/bin/sh"; }} // attrs);
                    ifd = drv {{ name = "ifd"; outputHashMode = "recursive"; outputHash = "{hash}"; }};
                  in {{
                    packages.importing = drv {{ name = "importing"; seed = import ifd; }};
                  }};
                }}"#
            ),
        )
        .unwrap();
        let flake_ref = format!("path:{}", flake.display());
        let evaluate = || {
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            let hook: RealiseHook = Box::new(move |derived_paths, attribute_path| {
                assert_eq!(derived_paths.len(), 1);
                seen.lock().unwrap().push(attribute_path.join("."));
                Ok(())
            });
            let evaluator =
                NixEvaluator::new(EvalMode::PureEvalOn, Some(hook), None, None, None).unwrap();
            let drv_path = evaluator
                .walker(&flake_ref, &[])
                .unwrap()
                .resolve("packages.importing", None)
                .unwrap()
                .drv_path;
            let fingerprint = evaluator.fingerprint(&flake_ref, &[]).unwrap().unwrap();
            drop(evaluator);
            let calls = calls.lock().unwrap().clone();
            (drv_path, calls, eval_cache_path(&fingerprint))
        };

        let (drv_path, imports, cache) = evaluate();
        let again = evaluate();
        std::fs::remove_file(&cache).unwrap();

        assert_eq!(imports, ["packages.importing"]);
        assert_eq!(again, (drv_path, Vec::new(), cache));
    }
}
