/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  outputs = _: let
    version = "1.0";
  in {
    checks.x86_64-linux.program = derivation {
      name = "program-${version}";
      pname = "program";
      inherit version;
      system = "x86_64-linux";
      builder = "@bash@/bin/bash";
      args = [ "-ec" "source $stdenv/setup; genericBuild" ];
      stdenv = "@stdenv@";
      nativeBuildInputs = [ "@cargo@" "@rustc@" ];
      src = ./package;
      buildPhase = ''
        runHook preBuild
        export CARGO_HOME=$TMPDIR/cargo-home
        cargo build --offline --release
        source ./check.sh
        runHook postBuild
      '';
      installPhase = "install -D target/release/program $out/bin/program";
    };
  };
}
