/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, ... }: {
  imports = [ ./default.nix ];

  boot.isContainer = true;
  networking = {
    firewall.enable = false;
    useDHCP = false;
    useHostResolvConf = lib.mkForce false;
  };

  services.resolved.enable = true;
}
