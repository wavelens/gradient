/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

let
  mk = name: deps: builtins.derivation {
    name = "grpc-${name}";
    system = builtins.currentSystem;
    builder = "/bin/sh";
    args = [ "-c" "echo ${toString deps} ${name} > $out" ];
  };
  base = mk "base" [ ];
  left = mk "left" [ base ];
  right = mk "right" [ base ];
in mk "top" [ left right ]
