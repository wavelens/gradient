# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
# SPDX-License-Identifier: AGPL-3.0-only

{ lib
, stdenvNoCC
, python3
, fetchurl
, writeText
, domain ? "gradient.ci"
}:
let
  root = ../..;

  python = python3.withPackages (ps: with ps; [
    jinja2
    mkdocs
    mkdocs-material
    pygments
    pymdown-extensions
  ]);

  mermaid = fetchurl {
    url = "https://registry.npmjs.org/mermaid/-/mermaid-11.12.0.tgz";
    hash = "sha256-k0kuTWCb6DZTpBxDX0y9fnRBn3+mtPyQqMmDGV9kr4I=";
  };

  docsConfig = writeText "website-mkdocs.yml" (builtins.toJSON {
    INHERIT = "mkdocs.yml";
    site_url = "https://${domain}/docs/";
    repo_url = null;
    theme = {
      font = false;
      logo = "logo.svg";
      favicon = "logo.svg";
      custom_dir = "website/website_docs_theme_overrides";
    };
    extra = {
      homepage = "https://${domain}/";
      social = [{
        icon = "fontawesome/brands/github";
        link = "https://github.com/wavelens/gradient";
      }];
    };
  });
in stdenvNoCC.mkDerivation {
  pname = "gradient-website";
  version = "1.0.0";

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/mkdocs.yml")
      (root + "/docs/src")
      (root + "/docs/tools/searchable_details.py")
      (root + "/docs/generated")
      (root + "/website")
      (root + "/frontend/public/fonts/inter")
      (root + "/frontend/public/fonts/inter.css")
      (root + "/frontend/public/fonts/space-mono")
      (root + "/frontend/public/fonts/space-mono.css")
      (root + "/logo/logo-transparent.svg")
      (root + "/logo/logo-outlined.svg")
    ];
  };

  nativeBuildInputs = [ python ];

  buildPhase = ''
    runHook preBuild

    tar -xzf ${mermaid} -C website/website_docs_theme_overrides --strip-components=2 package/dist/mermaid.min.js
    cp logo/logo-outlined.svg website/website_docs_theme_overrides/logo.svg
    sed -i '/img\.shields\.io/d' docs/src/index.md
    cp ${docsConfig} website-mkdocs.yml
    mkdocs build --strict --config-file website-mkdocs.yml --site-dir site/docs

    python3 website/render_website_pages.py website site
    cp website/website-pages.css site/
    cp -r frontend/public/fonts site/fonts
    cp logo/logo-transparent.svg site/logo.svg
    cp logo/logo-outlined.svg site/favicon.svg

    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    cp -r site $out
    runHook postInstall
  '';

  meta = {
    description = "Static website for gradient.ci with Gradient docs under /docs/";
    homepage = "https://${domain}";
    license = lib.licenses.agpl3Only;
  };
}
