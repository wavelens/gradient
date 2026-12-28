/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ system }:
let
  pkgs = import <nixpkgs> { inherit system; };
  inherit (pkgs) lib;

  packageDerivationPathOrNull = package:
    (builtins.tryEval (if lib.isDerivation package then package.drvPath else null)).value;
  evaluablePerlPackagePaths = lib.filter lib.isString (map packageDerivationPathOrNull (lib.attrValues pkgs.perlPackages));

  exampleSystem = import <nixpkgs/nixos/lib/eval-config.nix> {
    inherit system;
    modules = [{
      boot.loader.grub.enable = false;
      fileSystems."/" = { device = "/dev/sda1"; fsType = "ext4"; };
      services = {
        openssh.enable = true;
        postgresql.enable = true;
      };
      system.stateVersion = "25.05";
    }];
  };
in
assert lib.length evaluablePerlPackagePaths > 1000;
lib.concatLines (evaluablePerlPackagePaths ++ [ exampleSystem.config.system.build.toplevel.drvPath ])
