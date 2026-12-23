/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  statePwHash = pkgs.writeText "state-pw-hash" "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";
in {
  value = pkgs.testers.runNixOSTest ({ pkgs, lib, ... }: {
    name = "gradient-local-worker";
    globalTimeout = 900;

    nodes = {
      machine = { pkgs, lib, ... }: {
        imports = [ ../../../modules/gradient.nix ../../harness/server-secrets.nix ];

        environment.systemPackages = with pkgs; [ curl jq ];

        services = {
          postgresql.package = pkgs.postgresql_19;
          gradient = {
            enable = true;
            frontend.enable = false;
            useTls = false;
            postgres.enable = true;
            domain = "gradient.local";
            log.level.default = "debug";

            state.users.admin = {
              email = "admin@gradient.local";
              password_file = toString statePwHash;
              email_verified = true;
              superuser = true;
            };

            # Enabling the worker is the entire configuration under test.
            # No worker id, token, peers file or UI step is needed.
            worker.enable = true;
          };
        };
      };
    };

    interactive.nodes = {
      machine = import ../../modules/debug-host.nix;
    };

    testScript = builtins.readFile ../../harness/journal_search.py + builtins.readFile ./test.py;
  });
}
