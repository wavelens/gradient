/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

# The upstream cache provides lib1 without the man output, and no consumer needs man. So the cache substitutes lib1 with man marked as unneeded.
{
  name = "upstream-partial-outputs";
  derivations = {
    src1 = { fixedOutput = true; name = "src"; };
    lib1 = {
      name = "lib";
      deps = [ "src1" ];
      outputs = { out = { }; man.exportToCache = false; };
      present.cache = true;
    };
    app1 = {
      deps = [ "lib1" ];
      outputs.out.references = [ "lib1.out" ];
      present.cache = true;
    };
  };
  entryPoints = [ "app1" ];
}
