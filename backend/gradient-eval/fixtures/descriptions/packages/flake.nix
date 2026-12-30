/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  outputs = { self }: {
    lib.package = system: name: buildAttributes: otherAttributes:
      derivation ({ inherit name system; builder = "builtin:buildenv"; } // buildAttributes) // otherAttributes;

    legacyPackages = builtins.listToAttrs (map
      (system:
        let package = self.lib.package system; in {
          name = system;
          value = {
            tool = package "tool" { } { meta.license.spdxId = "MIT"; };
            libraryUser = package "libraryUser" { buildInputs = [ self.legacyPackages.${system}.tool ]; } { };

            packageWithDerivationSource = package "packageWithDerivationSource-1.0"
              { pname = "packageWithDerivationSource"; src = package "source" { } { }; }
              { };

            brokenHomepage = package "brokenHomepage" { } {
              meta = { homepage = "x" + 1; license.spdxId = "MIT"; };
            };
            brokenMeta = package "brokenMeta" { } {
              meta = { }.nothing;
              src.url = "https://example.com/brokenMeta.tar.gz";
            };
            throwingLicense = package "throwingLicense" { } {
              meta = { homepage = "https://example.com"; license = throw "unknown license"; };
            };
            wrongTypes = package "wrongTypes" { } {
              meta = { homepage = [ "https://example.com" ]; license = 1; identifiers = { cpe = { }; purls = "purl"; }; };
              src.urls = [ 1 ];
            };

            typeError = 1 + "x";
            badDrv = { type = "derivation"; outPath = "/badDrv"; drvPath = 1 + "x"; };
          };
        }) [ "x86_64-linux" "aarch64-linux" ]);
  };
}
