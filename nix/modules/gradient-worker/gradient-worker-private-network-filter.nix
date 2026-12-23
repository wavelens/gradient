/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, config, ... }: let
  cfg = config.services.gradient.worker;
  privateNetworks = lib.importJSON ../../../backend/gradient-util/private_networks.json;
in {
  config = lib.mkIf (cfg.enable && cfg.allowedPrivateNetworks != null) {
    systemd.services = lib.genAttrs ([ "gradient-worker" "nix-daemon" ]
      ++ lib.optional (cfg.capabilities.exec && cfg.exec.runWithoutVm) "gradient-host-agent@") (_: {
        serviceConfig = {
          IPAddressAllow = [ "localhost" ] ++ cfg.allowedPrivateNetworks;
          IPAddressDeny = privateNetworks.ipv4 ++ privateNetworks.ipv6;
        };
      });
  };
}
