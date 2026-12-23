/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, fetchPnpmDeps
, gradient-logo
, nodejs
, pnpm
, pnpmConfigHook
, stdenv
}: stdenv.mkDerivation (finalAttrs: {
  pname = "gradient-frontend";
  version = "2.1.1";
  __structuredAttrs = true;

  src = lib.cleanSourceWith {
    filter = name: type: !(type == "directory" && builtins.elem (baseNameOf name) [".github" "target" "node_modules" "dist" ".angular" "playwright-tests"]);
    src = lib.cleanSource ../../frontend;
  };

  pnpmDeps = fetchPnpmDeps {
    inherit pnpm;
    inherit (finalAttrs) version src;
    pname = "gradient-frontend";
    fetcherVersion = 4;
    hash = "sha256-6bLoX8HukBjpgedSy62mjpsHn/8YXtuydVgq0Lfcpxg=";
  };

  nativeBuildInputs = [
    nodejs
    pnpm
    pnpmConfigHook
  ];

  # The prebuilt `sass-embedded` Dart binary cannot run in the sandbox.
  # The pure-JS compiler is replacing it.
  env.NG_BUILD_SASS_EMBEDDED = "0";

  postPatch = ''
    install -Dm444 ${gradient-logo}/logo-transparent.svg public/images/logo.svg
    install -Dm444 ${gradient-logo}/logo-outlined.svg public/images/favicon.svg
    rm -f public/whats-new
    cp -r ${../../docs/whats-new} public/whats-new
  '';

  buildPhase = ''
    runHook preBuild

    pnpm run build

    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall

    mkdir -p $out/share/gradient-frontend
    cp -rL dist/gradient-frontend/browser/* $out/share/gradient-frontend/
    install -Dm444 dist/gradient-frontend/3rdpartylicenses.txt \
      $out/share/doc/gradient-frontend/3rdpartylicenses.txt

    runHook postInstall
  '';

  passthru.tests = finalAttrs.finalPackage.overrideAttrs {
    pname = "gradient-frontend-unittest";
    buildPhase = "pnpm exec ng test --watch=false";
    installPhase = "touch $out";
  };

  meta = {
    description = "Nix-CI for Teams (frontend)";
    homepage = "https://github.com/wavelens/gradient";
    license = lib.licenses.agpl3Only;
    platforms = lib.platforms.unix;
  };
})
