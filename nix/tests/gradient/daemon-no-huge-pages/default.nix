/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-daemon-no-huge-pages";
    globalTimeout = 300;

    nodes.machine = { lib, pkgs, ... }: {
      virtualisation.writableStore = true;

      nix = {
        package = pkgs.gradient-nix;
        settings = {
          sandbox = "relaxed";
          substituters = lib.mkForce [ ];
        };
      };
    };

    testScript = ''
      BUILDS = "${./builds.nix}"
    '' + builtins.readFile ./test.py;
  };
}
