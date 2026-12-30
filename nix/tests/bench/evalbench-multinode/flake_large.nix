/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */
{
  description = "Multinode evalbench flake with many NixOS machines";
  inputs.nixpkgs.url = "http://server/nixpkgs.tar.gz";
  outputs = { self, nixpkgs, ... }: let
    inherit (nixpkgs) lib;
    pkgs = import nixpkgs { system = "x86_64-linux"; };
    machine = name: (lib.nixosSystem {
      modules = [{
        boot.loader.grub.device = "/dev/vda";
        fileSystems."/" = {
          device = "/dev/vda1";
          fsType = "ext4";
        };
        networking.hostName = name;
        nixpkgs = { inherit pkgs; };
        system.stateVersion = "25.11";
      }];
    }).config.system.build.toplevel;
  in {
    hydraJobs.machines = lib.genAttrs (map (number: "machine-${toString number}") (lib.range 1 192)) machine;
  };
}
