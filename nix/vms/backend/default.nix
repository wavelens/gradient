/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib, ... }: {
  name = "development-backend";
  testScript = { nodes, ... }: ''
    start_all()

    machine.succeed("${lib.getExe pkgs.curl} http://gradient.local/api/v1/health -i --fail")

    machine.succeed("""
        ${lib.getExe pkgs.curl} \
        --fail \
        -X POST \
        -H "Content-Type: application/json" \
        -d '{"username": "test", "name": "Test User", "email": "test@localhost.localdomain", "password": "password"}' \
        http://gradient.local/api/v1/auth/basic/register
    """)

    token = machine.succeed("""
      set -o pipefail
      ${lib.getExe pkgs.curl} \
        --fail \
        -X POST \
        -H "Content-Type: application/json" \
        -d '{"loginname": "test", "password": "password"}' \
        http://gradient.local/api/v1/auth/basic/login \
        | ${lib.getExe pkgs.jq} -rj '.message'
    """)

    print(f"Got Token: {token}")

    machine.succeed("${lib.getExe pkgs.gradient-cli} config Server http://gradient.local")
    machine.succeed("${lib.getExe pkgs.gradient-cli} config AuthToken ACCESS_TOKEN".replace("ACCESS_TOKEN", token))
    machine.succeed("${lib.getExe pkgs.gradient-cli} project create --name testproject --display-name MyProject --description 'My Test Project'")
  '';

  interactive = {
    sshBackdoor.enable = true;
    nodes.machine.virtualisation.graphics = false;
  };

  nodes.machine = { config, pkgs, lib, ... }: {
    imports = [
      ../../modules/gradient.nix
    ];

    networking = {
      hosts = {
        "127.0.0.1" = [ "gradient.local" ];
      };

      firewall.enable = false;
    };
    documentation.enable = false;
    nix.settings.substituters = lib.mkForce [ ];
    virtualisation.forwardPorts = [
      {
        from = "host";
        host = { address = "127.0.0.1"; port = 2222; };
        guest.port = 22;
      }
      {
        from = "host";
        host = { address = "127.0.0.1"; port = 54321; };
        guest.port = config.services.postgresql.settings.port;
      }
    ];

    security.pam.services.sshd.allowNullPassword = true;
    services = {
      gradient = {
        enable = true;
        domain = "gradient.local";
        useTls = false;
        reverseProxy.nginx.enable = true;
        postgres.enable = true;
        frontend.enable = false;
        registration.enable = true;
        secrets = {
          jwtFile = toString (pkgs.writeText "jwtSecret" "8a2eb7ba959570ff8842f148207524c7b8d731d7a1998584105e951599221f9d");
          cryptFile = toString (pkgs.writeText "cryptSecret" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK");
        };
      };

      postgresql = {
        package = pkgs.postgresql_19;
        enableTCPIP = true;
        authentication = ''
          host  all      all     10.0.2.2/32    trust
        '';

        settings = {
          log_connections = true;
          logging_collector = true;
          log_disconnections = true;
          log_destination = lib.mkForce "syslog";
        };
      };

      openssh = {
        enable = true;
        settings = {
          PermitRootLogin = "yes";
          PermitEmptyPasswords = "yes";
        };
      };
    };
  };
}
