/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */
{
  outputs = _: let
    build = name: script: attributes: derivation ({
      inherit name;
      system = "@system@";
      builder = "/bin/sh";
      args = [ "-c" script ];
    } // attributes);

    contentAddressed = outputHashMode: {
      __contentAddressed = true;
      outputHashAlgo = "sha256";
      inherit outputHashMode;
    };

    copyText = path: ''read -r text < ${path}; printf %s "$text" > $out'';

    contentAddressedInput = build "content-addressed-input" "echo content-addressed > $out" (contentAddressed "recursive");
    impureInput = build "impure-input" "echo impure > $out" { __impure = true; };
    generated = build "generated" "echo generated > $out" (contentAddressed "recursive");
    generatedDrv = build "generated.drv"
      (copyText (builtins.unsafeDiscardOutputDependency generated.drvPath))
      (contentAddressed "text");
  in {
    packages."@system@" = {
      inputAddressed = build "input-addressed" (copyText contentAddressedInput) { };
      impure = build "impure" (copyText impureInput) { __impure = true; };
      dynamicDerivation = build "dynamic-derivation"
        (copyText (builtins.outputOf generatedDrv.outPath "out"))
        (contentAddressed "recursive");
    };
  };
}
