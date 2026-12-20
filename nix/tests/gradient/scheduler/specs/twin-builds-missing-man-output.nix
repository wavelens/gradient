/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

# lib1 and lib2 are twins with identical output paths. app2 can come from the upstream cache and reference a man output that no caches store. app3 can build on app2, so evaluation can complete only when the twin can build man.
let base = import ./upstream-partial-outputs.nix; in
base // {
  derivations = base.derivations // {
    src2 = { fixedOutput = true; sameAs = "src1"; };
    lib2 = {
      sameAs = "lib1";
      deps = [ "src2" ];
      outputs = { out = { }; man = { }; };
    };
    app2 = {
      deps = [ "lib2" ];
      outputs.out.references = [ "lib2.man" ];
      present.cache = true;
    };
    app3.deps = [ "app2" ];
  };
  entryPoints = [ "app3" ];
}
