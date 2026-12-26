/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: {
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
              password_file = "/etc/gradient/secrets/admin_password";
              email_verified = true;
              superuser = true;
            };

            # Enabling the worker is the entire configuration under test.
            # No worker id, token, peers file or UI step is needed.
            worker = {
              enable = true;
              build.metrics = true;
            };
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
