/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib
, writeShellApplication
, coreutils
, jq
, gradient-cli-mcpb
}:
let
  inherit (gradient-cli-mcpb) releaseUrl registryServer registryPackage;
in
writeShellApplication {
  name = "print-registry-entry";
  runtimeInputs = [ coreutils jq ];

  text = ''
    for bundle in "$@"; do
      jq -n \
        --argjson package ${lib.escapeShellArg (builtins.toJSON registryPackage)} \
        --arg identifier "${releaseUrl}/$(basename "$bundle")" \
        --arg fileSha256 "$(sha256sum "$bundle" | cut -d ' ' -f 1)" \
        '$package + {identifier: $identifier, fileSha256: $fileSha256}'
    done | jq -s \
      --argjson server ${lib.escapeShellArg (builtins.toJSON registryServer)} \
      '$server + {packages: .}'
  '';
}
