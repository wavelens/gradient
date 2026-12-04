/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

let
  base = import ./upstream-never-copy.nix;
in
base // {
  derivations = base.derivations // {
    client = {
      deps = [ "lib" ];
      outputs.out.references = [ "lib.out" ];
    };
  };
  entryPoints = [ "app" "client" ];
}
