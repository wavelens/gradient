/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-exec-without-vm";
    globalTimeout = 600;

    nodes.machine = { lib, ... }: {
      imports = [ ../../../modules/gradient-worker ];

      services.gradient.worker = {
        enable = true;
        serverUrl = "ws://127.0.0.1:9/proto";
        capabilities.exec = true;
        exec.runWithoutVm = true;
      };

      systemd.services.gradient-worker.wantedBy = lib.mkForce [ ];
    };

    testScript = builtins.readFile ./test.py;
  };
}
