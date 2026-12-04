/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  statePwHash = pkgs.writeText "state-pw-hash" "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";

  channelTarballs = pkgs.runCommand "upstream-channel-tarballs" { nativeBuildInputs = [ pkgs.xz ]; } (
    pkgs.lib.concatMapStrings (version: ''
      mkdir -p work/nixpkgs-${version} $out
      cp ${pkgs.writeText "default.nix" ''
        { ... }: {
          hello = derivation {
            name = "hello-${version}";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "echo ${version} > $out" ];
          };
        }
      ''} work/nixpkgs-${version}/default.nix
      tar -C work -cJf $out/nixpkgs-${version}.tar.xz nixpkgs-${version}
    '') [ "1" "2" ]
  );
in {
  value = pkgs.testers.runNixOSTest ({ pkgs, lib, ... }: {
    name = "gradient-channel";
    globalTimeout = 1800;

    nodes.machine = { pkgs, lib, ... }: {
      imports = [ ../../../modules/gradient.nix ];

      documentation.enable = false;
      virtualisation = {
        cores = 2;
        memorySize = 3072;
        writableStore = true;
      };

      networking.hosts."127.0.0.1" = [ "gradient.local" "testHostName" ];

      nix.settings = {
        experimental-features = [ "nix-command" "flakes" ];
        substituters = lib.mkForce [ ];
      };

      environment = {
        systemPackages = with pkgs; [ curl git gradient-cli jq ];
        etc."gitconfig".text = ''
          [safe]
            directory = *
        '';
      };

      systemd = {
        services.upstream-channel-server = {
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            ExecStartPre = "${pkgs.bash}/bin/sh -c 'test -e /var/lib/upstream-channel/current || echo 1 > /var/lib/upstream-channel/current'";
            ExecStart = "${lib.getExe pkgs.python3} ${./channel_server.py} ${channelTarballs} /var/lib/upstream-channel/current http://testHostName:8080 8080";
            StateDirectory = "upstream-channel";
          };
        };
        tmpfiles.rules = [ "d /var/lib/git 0755 git git" ];
      };

      services = {
        postgresql.package = pkgs.postgresql_19;

        gitDaemon = {
          enable = true;
          basePath = "/var/lib/git/";
          exportAll = true;
        };

        gradient = {
          enable = true;
          frontend.enable = false;
          reverseProxy.nginx.enable = true;
          useTls = false;
          postgres.enable = true;
          domain = "gradient.local";
          secrets = {
            jwtFile = toString (pkgs.writeText "jwtSecret" "b68a8eaa8ebcff23ebaba1bd74ecb8a2eb7ba959570ff8842f148207524c7b8d731d7a1998584105e951599221f9dcd20e41223be17275ca70ab6f7e6ecafa8d4");
            cryptFile = toString (pkgs.writeText "cryptSecret" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK");
          };
          log.level.default = "debug";
          outbound.allowedNonPublicNetworkTargets = [ "testHostName" ];

          state.users.admin = {
            email = "admin@gradient.local";
            password_file = toString statePwHash;
            email_verified = true;
            superuser = true;
          };

          worker.enable = true;
        };
      };
    };

    interactive.nodes.machine = import ../../modules/debug-host.nix;

    testScript = builtins.readFile ./test.py;
  });
}
