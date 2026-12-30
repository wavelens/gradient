/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  test_repository = pkgs.runCommand "compile-cache-test-repository" { } ''
    cp -r --no-preserve=mode ${./repository} $out
    substituteInPlace $out/flake.nix \
      --replace-fail @bash@ ${pkgs.bash} \
      --replace-fail @stdenv@ ${pkgs.stdenv} \
      --replace-fail @cargo@ ${pkgs.cargo} \
      --replace-fail @rustc@ ${pkgs.rustc}
  '';
  compilers = pkgs.closureInfo { rootPaths = with pkgs; [ bash stdenv cargo rustc ]; };
  compilersInSandbox = pkgs.runCommand "compilers-in-sandbox.conf" { } ''
    echo "extra-sandbox-paths = $(tr '\n' ' ' < ${compilers}/store-paths)" > $out
  '';
  webhookSecret = "compile-cache-webhook-secret";
in {
  value = pkgs.testers.runNixOSTest ({ pkgs, lib, ... }: {
    name = "gradient-compile-cache";
    globalTimeout = 1800;

    nodes = {
      machine = { pkgs, lib, ... }: {
        imports = [ ../../../modules/gradient.nix ../../harness/server-secrets.nix ];

        virtualisation = {
          cores = 4;
          memorySize = 4096;
          diskSize = 8192;
          writableStore = true;
          additionalPaths = [ test_repository ];
        };

        nix = {
          settings.substituters = lib.mkForce [ ];
          extraOptions = "include ${compilersInSandbox}";
        };

        systemd.tmpfiles.rules = [ "d /var/lib/git 0755 git git" ];

        environment = {
          systemPackages = with pkgs; [ curl git jq openssl ];
          etc = {
            "gitconfig".text = ''
              [safe]
                directory = *
              [user]
                name = test
                email = test@example.com
            '';
            "gradient/secrets/webhook" = {
              mode = "0600";
              user = "gradient";
              group = "gradient";
              text = webhookSecret;
            };
          };
        };

        services = {
          postgresql.package = pkgs.postgresql_19;

          gitDaemon = {
            enable = true;
            basePath = "/var/lib/git";
            exportAll = true;
          };

          gradient = {
            enable = true;
            frontend.enable = false;
            useTls = false;
            postgres.enable = true;
            domain = "gradient.local";
            log.level.default = "debug";
            outbound.allowedNonPublicNetworkTargets = [ "localhost" ];
            worker.enable = true;

            state = {
              users.admin = {
                email = "admin@gradient.local";
                password_file = "/etc/gradient/secrets/admin_password";
                email_verified = true;
                superuser = true;
              };

              projects.project = {
                private_key_file = "/etc/gradient/secrets/project_ssh_key";
                teams = [ { team = "server"; users = false; workers = true; } ];
                created_by = "admin";
              };

              caches.main = {
                signing_key_file = "/etc/gradient/secrets/main_cache_key";
                projects = [ "project" ];
                upstream_caches = [ ];
                created_by = "admin";
              };

              git_host_connections.git-host = {
                owner = "project/project";
                git_host_type = "gitea";
                base_url = "http://localhost:3999";
                secret_file = "/etc/gradient/secrets/webhook";
                created_by = "admin";
              };

              tasks.program = {
                project = "project";
                repository = "git://localhost/main/program";
                wildcard = [ "checks.x86_64-linux.*" ];
                git_host_connection = "git-host";
                report_status = false;
                enable_compile_cache = true;
                created_by = "admin";
                triggers = [{
                  type = "reporter_pull_request";
                  config.require_approval = false;
                }];
              };
            };
          };
        };
      };
    };

    interactive.nodes = {
      machine = import ../../modules/debug-host.nix;
    };

    testScript = ''
      TEST_REPOSITORY = "${test_repository}"
      WEBHOOK_SECRET = "${webhookSecret}"
    '' + builtins.readFile ./test.py;
  });
}
