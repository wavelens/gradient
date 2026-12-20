/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

# The out and dev outputs of lib exist in the upstream cache, but bin is absent. The dev output referenced bin. bin and dev are unneeded. A worker can build app with only lib.out and complete the evaluation.
{
  name = "dev-output-references-missing-bin";
  derivations = {
    src = { fixedOutput = true; };
    lib = {
      deps = [ "src" ];
      outputs = {
        out = { };
        dev.references = [ "lib.bin" ];
        bin.exportToCache = false;
      };
      present.cache = true;
    };
    app = {
      deps = [ "lib" ];
      outputs.out.references = [ "lib.out" ];
    };
  };
  entryPoints = [ "app" ];
}
