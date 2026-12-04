/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

let
  base = import ./never-copy-extra-entry-answer-reuse.nix;
in
base // {
  derivations = base.derivations // {
    tool = {
      deps = [ "lib" ];
      outputs.out.references = [ "lib.out" ];
    };
  };
  entryPoints = base.entryPoints ++ [ "tool" ];
}
