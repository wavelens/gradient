/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs }: let
  units = (pkgs.nixos [
    ../modules/gradient.nix
    {
      boot.isContainer = true;
      services.gradient.worker = {
        enable = true;
        serverUrl = "wss://localhost/proto";
        capabilities.exec = true;
        exec.runWithoutVm = true;
      };
    }
  ]).config.systemd.units;
  unitFile = name: "${units.${name}.unit}/${name}";
in pkgs.runCommand "host-agent-systemd-units" { } ''
  install -Dm644 ${unitFile "gradient-host-agent@.service"} "$out/gradient-host-agent@.service"
  install -Dm644 ${unitFile "gradient-host-agent@.socket"} "$out/gradient-host-agent@.socket"
''
