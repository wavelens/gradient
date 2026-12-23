/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  statePwHash = pkgs.writeText "state-pw-hash" "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";
  secretsDir = "/var/lib/gradient-secrets";
in {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-backup-restore";
    globalTimeout = 900;

    nodes = {
      machine = { pkgs, lib, ... }: {
        imports = [ ../../../modules/gradient.nix ];

        environment.systemPackages = with pkgs; [ curl gradient-cli openssl ];

        system.activationScripts.gradient-secrets = ''
          if [ ! -e ${secretsDir}/crypt ]; then
            install -d -m 700 ${secretsDir}
            ${lib.getExe pkgs.openssl} rand -base64 48 > ${secretsDir}/jwt
            ${lib.getExe pkgs.openssl} rand -base64 48 > ${secretsDir}/crypt
            install -m 600 ${statePwHash} ${secretsDir}/admin-password
          fi
        '';

        services = {
          postgresql.package = pkgs.postgresql_19;
          gradient = {
            enable = true;
            frontend.enable = false;
            useTls = false;
            postgres.enable = true;
            domain = "gradient.local";
            secrets = {
              jwtFile = "${secretsDir}/jwt";
              cryptFile = "${secretsDir}/crypt";
            };

            state.users.admin = {
              email = "admin@gradient.local";
              password_file = "${secretsDir}/admin-password";
              email_verified = true;
              superuser = true;
            };
          };

          postgresqlBackup = {
            enable = true;
            databases = [ "gradient" ];
            compression = "zstd";
            startAt = [ ];
          };

          restic.backups.gradient = {
            repository = "/var/restic-repository";
            passwordFile = toString (pkgs.writeText "restic-password" "restic-password");
            initialize = true;
            paths = [
              "/var/backup/postgresql"
              "/var/lib/gradient"
              secretsDir
            ];
            pruneOpts = [ "--keep-daily 7" "--keep-weekly 4" "--keep-monthly 6" ];
          };
        };

        systemd.services.restic-backups-gradient = {
          requires = [ "postgresqlBackup-gradient.service" ];
          after = [ "postgresqlBackup-gradient.service" ];
        };
      };
    };

    interactive.nodes = {
      machine = import ../../modules/debug-host.nix;
    };

    testScript = builtins.readFile ./test.py;
  };
}
