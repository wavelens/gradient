/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, stdenvNoCC
, zip
, gradient-cli-static
}:
let
  inherit (gradient-cli-static) version;
  platform = stdenvNoCC.hostPlatform.parsed;
  kernel = platform.kernel.name;

  description = "Find failed builds on the Gradient Nix CI server and read their logs.";
  repository = "https://github.com/wavelens/gradient";
  documentation = "https://gradient.ci/docs/guides/mcp/";

  settings = {
    server_url = {
      variable = "GRADIENT_SERVER";
      title = "Server URL";
      description = "URL of the Gradient server. Leave empty to use the login saved by `gradient login`.";
      sensitive = false;
    };
    api_token = {
      variable = "GRADIENT_TOKEN";
      title = "API Key";
      description = "API key for the Gradient server. Leave empty to use the login saved by `gradient login`.";
      sensitive = true;
    };
  };

  manifest = builtins.toJSON {
    manifest_version = "0.3";
    name = "gradient";
    display_name = "Gradient";
    inherit version description documentation;
    author = { name = "Wavelens GmbH"; url = "https://wavelens.io"; };
    repository = { type = "git"; url = repository; };
    homepage = "https://gradient.ci";
    license = "AGPL-3.0-only";
    server = {
      type = "binary";
      entry_point = "server/gradient";
      mcp_config = {
        command = "\${__dirname}/server/gradient";
        args = [ "mcp" ];
        env = lib.mapAttrs' (key: s: lib.nameValuePair s.variable "\${user_config.${key}}") settings;
      };
    };
    user_config = lib.mapAttrs (_: s: {
      type = "string";
      inherit (s) title description sensitive;
      required = false;
      default = "";
    }) settings;
    compatibility.platforms = [ kernel ];
  };

  fileName = "gradient-mcp-${kernel}-${platform.cpu.name}.mcpb";
in
stdenvNoCC.mkDerivation {
  pname = "gradient-cli-mcpb";
  inherit version manifest;
  passAsFile = [ "manifest" ];

  dontUnpack = true;
  nativeBuildInputs = [ zip ];

  buildPhase = ''
    mkdir -p bundle/server
    cp "$manifestPath" bundle/manifest.json
    cp ${lib.getExe gradient-cli-static} bundle/server/gradient
    find bundle -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
    (cd bundle && zip -X -D -9 "../${fileName}" manifest.json server/gradient)
  '';

  installPhase = ''
    install -Dm644 ${fileName} "$out/${fileName}"
  '';

  passthru = {
    releaseUrl = "${repository}/releases/download/v${version}";

    registryServer = {
      "$schema" = "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json";
      name = "io.github.wavelens/gradient";
      title = "Gradient";
      inherit version description;
      websiteUrl = documentation;
      repository = { url = repository; source = "github"; subfolder = "cli"; };
    };

    registryPackage = {
      registryType = "mcpb";
      transport.type = "stdio";
      environmentVariables = lib.mapAttrsToList (_: s: {
        name = s.variable;
        inherit (s) description;
        isSecret = s.sensitive;
        isRequired = false;
        format = "string";
      }) settings;
    };
  };

  meta = {
    description = "Gradient MCP server bundle";
    homepage = repository;
    license = lib.licenses.agpl3Only;
    platforms = lib.platforms.unix;
  };
}
