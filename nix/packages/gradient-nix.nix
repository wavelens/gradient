/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, mimalloc
, nixpkgs
, nixVersions
, runCommand
, stdenv
}:
let
  # mimalloc requests huge pages from the kernel with madvise(). On hosts with fragmented memory the
  # kernel searches for a free 2 MB block, and that can delay each Nix startup by over 1 second. The
  # documented CMake option MI_NO_THP turns off huge pages for the whole process with prctl(), and builds
  # that the Nix daemon starts inherit it. The preprocessor definition MI_NO_THP only removes the madvise() call.
  mimallocNoHugePages = mimalloc.overrideAttrs (previousAttrs: {
    cmakeFlags = previousAttrs.cmakeFlags or [ ] ++ [ (lib.cmakeFeature "MI_EXTRA_CPPDEFS" "MI_NO_THP=1") ];
  });

  patchedNixWithoutProfile = (nixVersions.nixComponents_2_36.appendPatches (
    # We would love someone getting this upstream!
    map (patch: ../patches/nix + "/${patch}") (builtins.attrNames (builtins.readDir ../patches/nix))
  )).overrideScope (_: _: {
    withAWS = false;
  } // lib.optionalAttrs stdenv.hostPlatform.isLinux { mimalloc = mimallocNoHugePages; });

  canBuildWithProfile = stdenv.hostPlatform.isLinux
    && stdenv.cc.isGNU
    && !stdenv.hostPlatform.isStatic
    && stdenv.buildPlatform.canExecute stdenv.hostPlatform;

  addMesonOptionAndFlags = previousBuildAttrs: mesonOption: extraFlags: {
    mesonFlags = previousBuildAttrs.mesonFlags or [ ] ++ [ mesonOption ];
    env = previousBuildAttrs.env or { } // {
      NIX_CFLAGS_COMPILE = toString [ (previousBuildAttrs.env.NIX_CFLAGS_COMPILE or "") extraFlags ];
    };
  };

  instrumentedNix = patchedNixWithoutProfile.overrideAllMesonComponents (_: previousBuildAttrs:
    addMesonOptionAndFlags previousBuildAttrs "-Db_pgo=generate" "-fprofile-reproducible=parallel-runs" // {
      separateDebugInfo = false;
    });

  exampleWithCounterFiles = runCommand "nix-code-counters"
    {
      nativeBuildInputs = [ (instrumentedNix.nix-cli.override { withMimalloc = false; }) ];
      env = {
        GC_DONT_GC = "1";
        NIX_CONFIG = "restrict-eval = true";
        NIX_PATH = "nixpkgs=${nixpkgs}:record-library-usage=${./record-library-usage.nix}";
      };
    } ''
    export HOME=$TMPDIR NIX_CONF_DIR=$TMPDIR NIX_STATE_DIR=$TMPDIR GCOV_PREFIX=$TMPDIR/gcov-counter-dir
    nix-instantiate --eval --raw --store "dummy://?read-only=false" "<record-library-usage>" \
      --argstr system ${stdenv.hostPlatform.system}
    find "$GCOV_PREFIX" -name "*.gcda" | while read -r counter_file; do
      install -Dm644 "$counter_file" "$out/''${counter_file##*/src/}"
    done
  '';

  librariesWithDifferentPackageNames = lib.attrNames
    (lib.filterAttrs (name: library: library.pname != name) patchedNixWithoutProfile.nix-everything.libs);

  # GCC can optimize the libraries with the counts that were recorded during an example evaluation.
  profileOptimizedLibraries = patchedNixWithoutProfile.overrideAllMesonComponents (_: previousBuildAttrs:
    lib.optionalAttrs (patchedNixWithoutProfile.nix-everything.libs ? ${previousBuildAttrs.pname}) (
      addMesonOptionAndFlags previousBuildAttrs "-Db_pgo=use" "-fprofile-partial-training -Werror=missing-profile" // {
        preBuild = ''
          cp -r --no-preserve=mode "${exampleWithCounterFiles}/''${PWD##*/src/}/." .
        '' + previousBuildAttrs.preBuild or "";
      }
    ));
in
lib.throwIf (canBuildWithProfile && librariesWithDifferentPackageNames != [ ])
  "These Nix libraries have package names that differ from the names in the library list, and they build without a recorded profile: ${toString librariesWithDifferentPackageNames}"
  (if canBuildWithProfile then profileOptimizedLibraries else patchedNixWithoutProfile).nix-everything
