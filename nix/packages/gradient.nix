/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, cacert
, cargo-shear
, craneLib
, e2fsprogs
, git
, installShellFiles
, llvmPackages
, nss_wrapper
, gradient-nix
, libgit2
, libssh2
, openssh
, openssl
, pkg-config
, pkgs
, postgresql_19
, postgresqlTestHook
, protobuf
, python3
, sqlite
, stdenv
  # Build without the server, daemon, guest agent and exec jobs (commands that run inside a virtual
  # machine). The server, daemon and guest agent need Linux, so macOS builds always use this setting.
, workerOnly ? stdenv.hostPlatform.isDarwin
, virtiofsd
, xz
, zlib
, zstd
}:
let
  version = "2.1.1";

  testStore = import ../scripts/store.nix { inherit pkgs; };

  workerOnlyCargoArgs = "--locked -p gradient-worker --no-default-features";

  unfilteredRoot = ../../backend;

  depsSrc = lib.fileset.toSource {
    root = unfilteredRoot;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources unfilteredRoot)
      (lib.fileset.fileFilter (file: file.hasExt "md") unfilteredRoot)
    ];
  };

  src = lib.fileset.toSource {
    root = unfilteredRoot;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources unfilteredRoot)
      (lib.fileset.fileFilter (file: file.hasExt "md") unfilteredRoot)
      (lib.fileset.fileFilter (file: file.hasExt "nix") unfilteredRoot)
      (lib.fileset.fileFilter (file: file.hasExt "sql") unfilteredRoot)
      (lib.fileset.fileFilter (file: file.hasExt "json") ../../backend/gradient-db/tests)
      (lib.fileset.fileFilter (file: file.hasExt "json") ../../backend/gradient-daemon/tests)
      ../../backend/gradient-daemon/proto
      ../../backend/gradient-default-lock-file-readers/fixtures
      ../../backend/gradient-sbom/fixtures
      ../../backend/gradient-sbom-wasm/fixtures
      ../../backend/gradient-worker/fixtures
      ../../backend/gradient-sbom/src/scancode-licenses.json
      ../../backend/gradient-types/options.json
      ../../backend/gradient-util/private_networks.json
      ../../backend/gradient-worker/options.json
      ../../backend/gradient-worker/src/compiler_cache/rust_setup.sh
      ../../backend/gradient-wire/schema
      ../../backend/gradient-ssh/testdata
      ../../backend/gradient-sops/tests/fixtures
    ];
  };

  cargoVendorDir = craneLib.vendorCargoDeps {
    src = depsSrc;
    overrideVendorGitCheckout = _ps: drv:
      drv.overrideAttrs (old: {
        postPatch = (old.postPatch or "") + ''
          find . -name "Cargo.toml" | xargs sed -i '/^readme\s*=/d'
        '';
      });
  };

  commonArgs = {
    inherit src cargoVendorDir;
    strictDeps = true;
    __structuredAttrs = true;

    env = {
      CARGO_INCREMENTAL = "0";
      LIBCLANG_PATH = "${llvmPackages.libclang.lib}/lib";
      LIBGIT2_NO_VENDOR = "1";
      LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";
      ZSTD_SYS_USE_PKG_CONFIG = "1";
    } // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      BINDGEN_EXTRA_CLANG_ARGS = "--sysroot=${stdenv.cc.libc.dev}";
    };

    cargoExtraArgs =
      if workerOnly then workerOnlyCargoArgs else "--locked --features gradient-daemon/mock";

    nativeBuildInputs = [
      installShellFiles
      pkg-config
      protobuf
    ];

    buildInputs = [
      git
      gradient-nix
      libgit2
      libssh2
      openssl
      sqlite
      xz
      zlib
      zstd
    ];
  };

  dummyrs = pkgs.writeText "dummy.rs" ''
    #![allow(clippy::all)]
    #![allow(dead_code)]
    fn main() {}
  '';

  cargoArtifacts = craneLib.buildDepsOnly (commonArgs // {
    src = depsSrc;
    inherit dummyrs;
  });

  buildLockfileReaderWasm = { pname, src, cargoArgs, profile }: craneLib.mkCargoDerivation {
    inherit pname version src cargoVendorDir;
    strictDeps = true;
    cargoArtifacts = null;
    doInstallCargoArtifacts = false;
    nativeBuildInputs = [
      craneLib.removeReferencesToVendoredSourcesHook
      llvmPackages.lld
    ];
    env.CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER = "wasm-ld";
    buildPhaseCargoCommand = ''
      cargo build --offline --lib --target wasm32-unknown-unknown --profile ${profile} ${cargoArgs}
    '';
    installPhaseCommand = "install -m 644 -D target/wasm32-unknown-unknown/${profile}/*.wasm $out/reader.wasm";
  };

  readersWorkspaceSources = craneLib.mkDummySrc {
    src = depsSrc;
    inherit dummyrs;
    extraDummyScript = ''
      rm -r $out/{gradient-lockfile-reader,gradient-default-lock-file-readers}/src
      cp -r ${../../backend/gradient-lockfile-reader/src} $out/gradient-lockfile-reader/src
      cp -r ${../../backend/gradient-default-lock-file-readers/src} \
        $out/gradient-default-lock-file-readers/src
    '';
  };

  lockFileReadersWasm = buildLockfileReaderWasm {
    pname = "gradient-default-lock-file-readers";
    src = readersWorkspaceSources;
    cargoArgs = "--locked -p gradient-default-lock-file-readers";
    profile = "wasm-small";
  };

  templateLockFileReaderWasm = buildLockfileReaderWasm {
    pname = "gradient-lock-file-reader-template";
    src = pkgs.runCommand "lock-file-reader-template-source" { } ''
      cp -r --no-preserve=mode ${../../docs/examples/lock-file-reader} $out
      cp ${../../backend/Cargo.lock} $out/Cargo.lock
      substituteInPlace $out/Cargo.toml --replace-fail \
        'git = "https://github.com/wavelens/gradient"' \
        'path = "${readersWorkspaceSources}/gradient-lockfile-reader"'
    '';
    cargoArgs = "";
    profile = "release";
  };

  commonArgsWithWasmPath = commonArgs // {
    env = commonArgs.env // {
      GRADIENT_WASM_PATH = "${lockFileReadersWasm}/reader.wasm";
    };
  };

  moldCraneLib = craneLib.overrideScope (_: _: {
    stdenvSelector = p:
      if p.stdenv.hostPlatform.isLinux then
        p.stdenvAdapters.useMoldLinker p.stdenv
      else
        p.stdenv;
  });

  testArtifacts = moldCraneLib.buildDepsOnly (commonArgs // {
    src = depsSrc;
    pname = "gradient-server-test";
    inherit dummyrs;
    CARGO_PROFILE = "test";

    # crane is starting with `cargo check --all-targets` to cache check artifacts.
    # Only clippy is reading those, and clippy is using the release layer.
    # That pass would cost six minutes for nothing here.
    buildPhaseCargoCommand = "cargoWithProfile build $cargoExtraArgs";
  });
in
craneLib.buildPackage ((if workerOnly then commonArgs else commonArgsWithWasmPath) // {
  inherit cargoArtifacts version;
  pname = "gradient";
  separateDebugInfo = true;

  # `separateDebugInfo` is exporting `NIX_RUSTFLAGS=-g -C strip=none` for the whole derivation.
  # The suite is its own check to keep full DWARF off the ~105 test targets.
  doCheck = false;

  outputs = if workerOnly then [ "out" ] else [ "out" "gate" "daemon" "guest" ];
  cargoExtraArgs =
    if workerOnly then
      workerOnlyCargoArgs
    else
      "--locked --workspace --exclude gradient-default-lock-file-readers --features sql-gate,api-spec,gradient-daemon/mock";

  postInstall = lib.optionalString (!workerOnly) ''
    mkdir -p $gate/bin $daemon/bin $guest/bin
    mv $out/bin/gradient-sql-gate $gate/bin/
    mv $out/bin/gradient-api-spec $gate/bin/
    mv $out/bin/gradient-daemon $daemon/bin/
    mv $out/bin/gradient-guest-agent $guest/bin/
    for output in $gate $daemon $guest; do
      removeReferencesToVendoredSources $output
    done
  '';

  passthru = {
    inherit lockFileReadersWasm templateLockFileReaderWasm;

    clippy = craneLib.cargoClippy (commonArgsWithWasmPath // {
      inherit cargoArtifacts;
      cargoClippyExtraArgs =
        lib.optionalString (!workerOnly) "--workspace " + "--all-targets -- -D warnings";
      doInstallCargoArtifacts = false;
    });

    unused-dependencies = craneLib.mkCargoDerivation (commonArgs // {
      cargoArtifacts = null;
      pnameSuffix = "-unused-dependencies";
      nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ cargo-shear ];
      buildPhaseCargoCommand = "cargo shear --deny-warnings --frozen";
      doInstallCargoArtifacts = false;
    });

    test-proxy = craneLib.mkCargoDerivation (commonArgs // {
      inherit cargoArtifacts;
      pnameSuffix = "-test-proxy";
      buildPhaseCargoCommand = "cargoWithProfile build --locked -p gradient-wire --example proxy_add_workers";
      installPhaseCommand = "install -Dm755 target/release/examples/proxy_add_workers -t $out/bin";
      doInstallCargoArtifacts = false;
      meta.mainProgram = "proxy_add_workers";
    });

    tests = moldCraneLib.cargoNextest (commonArgsWithWasmPath // {
      env = commonArgsWithWasmPath.env // {
        TEMPLATE_WASM_PATH = "${templateLockFileReaderWasm}/reader.wasm";
      };
      inherit version;
      cargoArtifacts = testArtifacts;
      CARGO_PROFILE = "test";
      cargoNextestExtraArgs = "--no-fail-fast --retries 2";
      doInstallCargoArtifacts = false;

      nativeCheckInputs = [ cacert e2fsprogs git gradient-nix openssh postgresql_19 postgresqlTestHook python3 ]
        ++ lib.optional stdenv.hostPlatform.isLinux virtiofsd;
      postgresqlTestUserOptions = "LOGIN CREATEDB";
      postgresqlExtraSettings = ''
        fsync = off
        max_connections = 500
        autovacuum = off
        shared_preload_libraries = 'pg_stat_statements'
        pg_stat_statements.max = 20000
      '';
      postgresqlTestSetupPost = ''
        psql -U postgres -c 'CREATE EXTENSION pg_stat_statements' -c "GRANT pg_read_all_stats TO $PGUSER"
      '';
      preCheck = ''
        ln -s ${testStore} ./test-store
        license_lists=../frontend/src/app/shared/spdx-license-search-box
        mkdir -p $license_lists
        ln -s ${../../frontend/src/app/shared/spdx-license-search-box/scancode-licenses.json} $license_lists/scancode-licenses.json
        ln -s ${../../frontend/src/app/shared/spdx-license-search-box/spdx-licenses.json} $license_lists/spdx-licenses.json
        export HOME=$TMPDIR/home NIX_CONFIG="experimental-features = nix-command flakes"
        for directory in STORE STATE LOG CONF; do
          export NIX_"$directory"_DIR=$TMPDIR/nix/$directory
        done
      '' + lib.optionalString stdenv.hostPlatform.isLinux ''
        # The Nix sandbox cannot resolve `localhost.` with a trailing dot. Tests use this name to reach
        # the loopback address without the check for the literal name `localhost`.
        printf "%s localhost localhost.\n" 127.0.0.1 ::1 > $TMPDIR/hosts
        export NSS_WRAPPER_HOSTS=$TMPDIR/hosts LD_PRELOAD=${nss_wrapper}/lib/libnss_wrapper.so
      '';

      postCheck = ''
        cargoWithProfile test --doc $cargoExtraArgs
      '' + lib.optionalString (!workerOnly) ''
        psql -U postgres -c 'SELECT pg_stat_statements_reset()'
        SPEED_TEST_JSON_DIR=$TMPDIR/scheduler-speed cargo nextest run --cargo-profile $CARGO_PROFILE \
          ${commonArgs.cargoExtraArgs} --run-ignored only --retries 0 --test-threads 1 \
          -E 'package(gradient-server) & test(/^scheduler_speed_test::/)'
        PYTHONPATH=${../tests/bench/evalbench}:${../tools/evalbench-inspector} \
          python3 ${../tests/bench/scheduler_speed_check}/write_report.py \
          $TMPDIR/scheduler-speed/measurements.json ${../tests/bench/scheduler_speed_check}/baseline.json $out
      '';
    });
  };

  meta = {
    description = "Nix-CI for Teams (backend)";
    homepage = "https://github.com/wavelens/gradient";
    license = lib.licenses.agpl3Only;
    platforms = lib.platforms.unix;
    mainProgram = if workerOnly then "gradient-worker" else "gradient-server";
  };
})
