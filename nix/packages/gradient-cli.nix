/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, cacert
, cargo-shear
, craneLib
, git
, installShellFiles
, llvmPackages
, gradient-nix
, libgit2
, openssl
, pkg-config
, stdenv
, writeText
, zlib
, zstd
, cargoFeatures ? [ ]
}:
let
  withEval = builtins.elem "eval" cargoFeatures;

  repoRoot = ../..;

  mdFiles = dir: lib.fileset.fileFilter (f: f.hasExt "md") dir;
  cliSrc = repoRoot + "/cli";
  evalSrc = repoRoot + "/backend/gradient-eval";
  src = lib.fileset.toSource {
    root = repoRoot;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources cliSrc)
      (mdFiles cliSrc)
      (craneLib.fileset.commonCargoSources evalSrc)
      (lib.fileset.fileFilter (f: f.hasExt "nix") evalSrc)
      (mdFiles evalSrc)
      (craneLib.fileset.commonCargoSources (repoRoot + "/backend/gradient-wildcard"))
      (craneLib.fileset.commonCargoSources (repoRoot + "/backend/gradient-api-types"))
      (repoRoot + "/docs/gradient-api.yaml")
    ];
  };

  cargoVendorDir = craneLib.vendorCargoDeps {
    inherit src;
    cargoLock = cliSrc + "/Cargo.lock";
    overrideVendorGitCheckout = _ps: drv:
      drv.overrideAttrs (old: {
        postPatch = (old.postPatch or "") + ''
          find . -name "Cargo.toml" | xargs sed -i '/^readme\s*=/d'
        '';
      });
  };

  cargoExtraArgs = lib.concatStringsSep " " (
    [ "--locked" ]
    ++ lib.optional (cargoFeatures != [ ]) "--features ${lib.concatStringsSep "," cargoFeatures}"
  );

  dummyrs = writeText "dummy.rs" ''
    #![allow(clippy::all)]
    #![allow(dead_code)]
    fn main() {}
  '';

  commonArgs = {
    inherit src cargoExtraArgs cargoVendorDir;
    strictDeps = true;
    sourceRoot = "${src.name}/cli";
    cargoToml = cliSrc + "/Cargo.toml";
    __structuredAttrs = true;

    env = {
      CARGO_INCREMENTAL = "0";
      LIBGIT2_NO_VENDOR = "1";
      ZSTD_SYS_USE_PKG_CONFIG = "1";
    } // lib.optionalAttrs withEval {
      LIBCLANG_PATH = "${llvmPackages.libclang.lib}/lib";
    } // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      BINDGEN_EXTRA_CLANG_ARGS = "--sysroot=${stdenv.cc.libc.dev}";
    };

    nativeBuildInputs = [
      installShellFiles
      pkg-config
    ];

    buildInputs = [
      libgit2
      openssl
      zlib
      zstd
    ] ++ lib.optionals (!stdenv.hostPlatform.isStatic) [
      git
      gradient-nix
    ];
  };

  # `mkDummySrc` is carrying over only a Cargo.lock at the source root.
  # The cli lock is living in a subdirectory and must be copied back by hand.
  cargoArtifacts = craneLib.buildDepsOnly (commonArgs // {
    inherit dummyrs;
    extraDummyScript = ''
      cp ${cliSrc + "/Cargo.lock"} $out/cli/Cargo.lock
    '';
  });
in
craneLib.buildPackage (commonArgs // rec {
  inherit cargoArtifacts;
  pname = "gradient-cli";
  version = "2.1.1";
  separateDebugInfo = true;

  doCheck = false;

  passthru = {
    clippy = craneLib.cargoClippy (commonArgs // {
      inherit cargoArtifacts;
      cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
      doInstallCargoArtifacts = false;
    });

    unused-dependencies = craneLib.mkCargoDerivation (commonArgs // {
      cargoArtifacts = null;
      pnameSuffix = "-unused-dependencies";
      nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ cargo-shear ];
      buildPhaseCargoCommand = "cargo shear --deny-warnings --frozen";
      doInstallCargoArtifacts = false;
    });

    tests = craneLib.cargoNextest (commonArgs // {
      inherit cargoArtifacts version;
      cargoNextestExtraArgs = "--workspace";
      doInstallCargoArtifacts = false;
      nativeCheckInputs = [ cacert ];
    });
  };

  postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    installShellCompletion --cmd gradient \
      --bash <($out/bin/gradient completion bash) \
      --fish <($out/bin/gradient completion fish) \
      --zsh <($out/bin/gradient completion zsh)
  '' + lib.optionalString stdenv.hostPlatform.isStatic ''
    mkdir -p $out/nix-support
    echo "file binary-dist $out/bin/gradient" >> $out/nix-support/hydra-build-products
  '';

  meta = {
    description = "Gradient cli tool";
    homepage = "https://github.com/wavelens/gradient";
    license = lib.licenses.agpl3Only;
    mainProgram = "gradient";
  };
})
