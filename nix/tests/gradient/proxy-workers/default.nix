/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;

  flake = pkgs.replaceVars ../multi-instance/flake_repository.nix { inherit system; };

  proxyId = "3fdd6409-b970-49bd-8497-403f207ac9dd";
  proxyToken = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
  addedWorkerId = "1483a363-c216-443b-9b81-c8d48c6cd313";
  proxyConfigFile = "/var/lib/test-proxy/config.json";
in {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-proxy-workers";
    globalTimeout = 1800;

    defaults = {
      networking.firewall.enable = false;
      documentation.enable = false;
      nix.settings.substituters = lib.mkForce [ ];
      virtualisation = {
        cores = 2;
        memorySize = lib.mkDefault 2048;
        diskSize = 4096;
        writableStore = true;
      };
    };

    nodes = {
      server = { pkgs, ... }: {
        imports = [ ../../../modules/gradient.nix ../../harness/server-secrets.nix ];

        environment = {
          systemPackages = [ pkgs.curl pkgs.git ];
          etc."gradient/secrets/proxy_token".text = proxyToken;
        };

        services = {
          postgresql.package = pkgs.postgresql_19;

          gradient = {
            enable = true;
            domain = "server";
            useTls = false;
            frontend.enable = false;
            postgres.enable = true;
            log.level.default = "debug";
            outbound.allowedNonPublicNetworkTargets = [ "server" ];

            proto.public = true;

            state = {
              users.admin = {
                email = "admin@example.com";
                password_file = "/etc/gradient/secrets/admin_password";
                superuser = true;
              };

              projects.project = {
                private_key_file = "/etc/gradient/secrets/project_ssh_key";
                created_by = "admin";
              };

              tasks.widgets = {
                project = "project";
                repository = "git://server/widgets";
                created_by = "admin";
                triggers = [{
                  type = "polling";
                  active = false;
                  config.interval_secs = 3600;
                }];
              };

              caches.main = {
                signing_key_file = "/etc/gradient/secrets/main_cache_key";
                projects = [ "project" ];
                public = true;
                upstream_caches = [ ];
                created_by = "admin";
              };

              workers.proxy = {
                worker_id = proxyId;
                display_name = "Test Proxy";
                projects = [ "project" ];
                token_file = "/etc/gradient/secrets/proxy_token";
                can_manage_workers = true;
                created_by = "admin";
              };
            };
          };

          gitDaemon = {
            enable = true;
            basePath = "/var/lib/git";
            exportAll = true;
          };
        };

        systemd.tmpfiles.rules = [
          "d /var/lib/git 0755 git git"
          "L+ /srv/flake.nix - - - - ${flake}"
        ];
      };

      proxy = {
        virtualisation.memorySize = 1024;
        environment.etc."proxy_token".text = proxyToken;

        systemd.services.test-proxy.serviceConfig = {
          ExecStart = "${lib.getExe pkgs.gradient.test-proxy} ws://server/proto ${proxyId} /etc/proxy_token ${proxyConfigFile}";
          StateDirectory = "test-proxy";
        };
      };

      worker = { lib, ... }: {
        imports = [ ../../../modules/gradient-worker ];

        nix.settings.extra-sandbox-paths = [ "/run/sandboxPipeDir" ];

        systemd = {
          services.gradient-worker.wantedBy = lib.mkForce [ ];

          tmpfiles.rules = [
            "d /run/sandboxPipeDir 0755 root root"
            "p /run/sandboxPipeDir/gate 0666 root root"
          ];
        };

        services.gradient.worker = {
          enable = true;
          id = addedWorkerId;
          serverUrl = "ws://server/proto";
          peersFile = "/run/worker_peers";
          build.metrics = true;
          capabilities = {
            eval = true;
            build = true;
          };
        };
      };
    };

    testScript = ''
      GIT = "${lib.getExe pkgs.git}"
      SYSTEM = "${system}"
      PROXY_ID = "${proxyId}"
      ADDED_WORKER_ID = "${addedWorkerId}"
      PROXY_CONFIG_FILE = "${proxyConfigFile}"
    '' + builtins.readFile ../standalone/checks.py + builtins.readFile ./test.py;
  };
}
