/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ system }: rec {
  upstreamOnlyDerivation = builtins.derivation {
    name = "upstream-only";
    inherit system;
    builder = "/bin/sh";
    args = [ "-c" "echo upstream-only > $out" ];
  };

  tinyReferencesLargeDerivation = builtins.derivation {
    name = "chain";
    inherit system;
    outputs = [ "out" "big" ];
    builder = "/bin/sh";
    args = [ "-c" "/run/current-system/sw/bin/head -c 200M /dev/urandom > $big && echo $big ${upstreamOnlyDerivation} > $out" ];
    __noChroot = true;
  };
}
