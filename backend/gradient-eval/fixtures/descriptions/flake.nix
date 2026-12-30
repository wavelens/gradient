/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  inputs = {
    brokenPackages.url = "path:./broken-packages";
    packages.url = "path:./packages";
  };

  outputs = { self, packages, brokenPackages }:
    let
      inherit (packages.legacyPackages.x86_64-linux) tool brokenHomepage brokenMeta badDrv;
      package = packages.lib.package "x86_64-linux";
      lib = package "lib" { } {
        meta = {
          homepage = "https://example.com/lib";
          license = [{ spdxId = "MIT"; } { spdxId = "Apache-2.0"; }];
          identifiers = {
            cpe = "cpe:2.3:a:example:lib:1.0:*:*:*:*:*:*:*";
            purls = [ "pkg:generic/lib@1.0" ];
          };
        };
        src.urls = [ "https://example.com/lib.tar.gz" "mirror://example/lib.tar.gz" ];
      };
    in
    {
      packages.x86_64-linux = {
        app = package "app" { buildInputs = [ lib ]; } { };
        stdenvUser = package "stdenvUser"
          {
            buildInputs = [
              (package "nixpkgsPackage" { } {
                stdenv = import ./pkgs/stdenv/generic;
                src.urls = [
                  "https://example.com/package.tar.gz"
                  "mirror://example/folder/package.tar.gz"
                  "mirror://withoutSlash/package.tar.gz"
                  "mirror://insecure/package.tar.gz"
                  "mirror://hashedMirrors/package.tar.gz"
                  "mirror://unknown/package.tar.gz"
                  "mirror://example"
                ];
              })
              (package "brokenMirrorPackage" { } {
                stdenv = import ./pkgs/stdenv/generic;
                src.urls = [ "mirror://broken/package.tar.gz" "https://example.com/package.tar.gz" ];
              })
              (package "otherStdenvPackage" { } { stdenv.mkDerivation = package; })
              (package "stdenvTextPackage" { } { stdenv = "text"; })
            ];
          }
          { };
        scriptUser = package "scriptUser" { script = "${tool}/bin/x"; } { };
        brokenMetaUser = package "brokenMetaUser" { buildInputs = [ brokenHomepage brokenMeta ]; } { };
        badDrvUser = package "badDrvUser" { buildInputs = [ lib badDrv ]; } { };
      };

      nixosConfigurations = {
        box.config.system.build.toplevel = package "nixos-system-box" { systemd = lib; } { };
        "box.example.com".config.system.build.toplevel = package "nixos-system-example" { } { };
      };
    };
}
