/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  inherit (pkgs) lib;

  flake = pkgs.replaceVars ./flake_repository.nix { system = pkgs.stdenv.hostPlatform.system; };

  workerToken = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
  workerIds = {
    worker1 = "b0000000-0000-0000-0000-000000000001";
    worker2 = "b0000000-0000-0000-0000-000000000002";
  };

  s3AccessKeyId = "GK0123456789abcdef01234567";
  s3SecretAccessKey = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

  sshHostKey = pkgs.runCommand "gradient-multi-instance-ssh-host-key" { nativeBuildInputs = [ pkgs.openssh ]; } ''
    mkdir $out
    ssh-keygen -q -t ed25519 -N "" -C "" -f $out/key
  '';

  workerModule = { lib, ... }: {
    imports = [ ../../../modules/gradient-worker ];

    nix.settings = {
      substituters = lib.mkForce [ ];
      extra-sandbox-paths = [ "/run/sandboxPipeDir" ];
    };

    systemd.tmpfiles.rules = [
      "d /run/sandboxPipeDir 0755 root root"
      "p /run/sandboxPipeDir/gate 0666 root root"
    ];

    services.gradient.worker = {
      enable = true;
      build.maxConcurrent = 2;
      capabilities = {
        eval = true;
        build = true;
      };
    };
  };

  topo = import ../../harness/topologies/direct.nix {
    inherit lib;
    token = workerToken;
    workers = lib.mapAttrs (_: id: { inherit id; module = workerModule; }) workerIds;
  };

  instanceModule = { pkgs, ... }: {
    imports = [ ../../../modules/gradient.nix ];

    nix.settings.substituters = lib.mkForce [ ];

    environment.etc."gradient/database_url" = {
      mode = "0600";
      text = "postgresql://gradient@server/gradient";
    };

    services.gradient = {
      enable = true;
      domain = "server";
      listenAddr = "0.0.0.0";
      reverseProxy.nginx.enable = false;
      proto.public = true;
      log.level.default = "debug";
      outbound.allowedNonPublicNetworkTargets = [ "server" ];
      database.urlFile = "/etc/gradient/database_url";

      secrets = {
        jwtFile = toString (pkgs.writeText "jwt-secret" "8f3c0e5b2d7a49e1b6c4f0a3d9e2b7c5a1f8e6d4c2b0a9f7e5d3c1b9a7f5e3d1c9b7a5f3e1d9c7b5a3f1e9d7c5b3a1");
        cryptFile = toString (pkgs.writeText "crypt-secret" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK");
      };

      storage.backend = "s3";

      s3 = {
        bucket = "gradient";
        region = "garage";
        endpoint = "http://server:3900";
        accessKeyId = s3AccessKeyId;
        secretAccessKeyFile = pkgs.writeText "s3-secret" s3SecretAccessKey;
      };

      ssh = {
        enable = true;
        hostKeyFile = "${sshHostKey}/key";
      };

      state = {
        users.admin = {
          email = "admin@example.com";
          password_file = toString (pkgs.writeText "admin-password" "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4");
          superuser = true;
        };

        projects.project = {
          private_key_file = toString (pkgs.writeText "project-key" ''
            -----BEGIN OPENSSH PRIVATE KEY-----
            b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
            QyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOgAAAJALQNCyC0DQ
            sgAAAAtzc2gtZWQyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOg
            AAAEAROowXB/e8+691yZgfHOASTPVyIM2Hx7U9RpmAtUda++V789QMO64j2Hz5WIXIcxCO
            oBFJGEslxgqdrLsyt+U6AAAABm5vbmFtZQECAwQFBgc=
            -----END OPENSSH PRIVATE KEY-----
          '');
          created_by = "admin";
        };

        git_host_connections.forge = {
          owner = "project/project";
          git_host_type = "gitea";
          base_url = "http://server:3001";
          access_token_file = toString (pkgs.writeText "forge-token" "fake-gitea-token");
          receives_events = false;
          reports_status = true;
          created_by = "admin";
        };

        tasks.widgets = {
          project = "project";
          repository = "git://server/acme/widgets";
          created_by = "admin";
          git_host_connection = "forge";
          report_status = true;
          triggers = [{
            type = "polling";
            config.interval_secs = 10;
          }];
        };

        caches.main = {
          signing_key_file = toString (pkgs.writeText "cache-key" "22yRW7p/hxuPRWJh9pcfGH0oXPk2MFUuG0wIA1rfq1BvDbvMqzMZS+er/BE8ucbxNSG5KZ8B0ELO4TJal8mZlw==");
          projects = [ "project" ];
          public = true;
          upstream_caches = [ ];
          created_by = "admin";
        };

        workers = lib.mapAttrs (_: id: {
          worker_id = id;
          projects = [ "project" ];
          token_file = toString (pkgs.writeText "worker-token" workerToken);
          created_by = "admin";
        }) topo.upstreamPeers;
      };
    };
  };
in
assert import ../../harness/contract.nix { inherit lib; topology = topo; workers = workerIds; };
{
  value = pkgs.testers.runNixOSTest {
    name = "gradient-multi-instance";
    globalTimeout = 2400;

    defaults = {
      networking.firewall.enable = false;
      documentation.enable = false;
      virtualisation = {
        cores = 2;
        memorySize = 1536;
        diskSize = 4096;
        writableStore = true;
      };
    };

    nodes = {
      server = { config, pkgs, ... }: {
        environment.systemPackages = [ pkgs.curl pkgs.git pkgs.garage_2 ];

        services = {
          postgresql = {
            enable = true;
            package = pkgs.postgresql_19;
            enableTCPIP = true;
            ensureDatabases = [ "gradient" ];
            ensureUsers = [{
              name = "gradient";
              ensureDBOwnership = true;
            }];
            authentication = ''
              host all all 0.0.0.0/0 trust
              host all all ::0/0 trust
            '';
            settings = {
              max_connections = 200;
              max_locks_per_transaction = 2048;
            };
          };

          garage = {
            enable = true;
            package = pkgs.garage_2;
            settings = {
              replication_factor = 1;
              consistency_mode = "consistent";
              rpc_bind_addr = "[::]:3901";
              rpc_secret = "5c1915fa04d0b6739675c61bf5907eb0fe3d9c69850c83820f51b4d25d13868c";
              s3_api = {
                s3_region = "garage";
                api_bind_addr = "[::]:3900";
                root_domain = ".s3.garage";
              };
            };
          };

          gitDaemon = {
            enable = true;
            basePath = "/var/lib/git";
            exportAll = true;
          };

          nginx = {
            enable = true;
            upstreams.gradient = {
              servers = {
                "instance1:3000" = { max_fails = 0; };
                "instance2:3000" = { max_fails = 0; };
              };
            };
            virtualHosts.server = {
              default = true;
              locations."/" = {
                proxyPass = "http://gradient";
                proxyWebsockets = true;
                extraConfig = ''
                  proxy_set_header Host $host;
                  proxy_set_header X-Forwarded-For $remote_addr;
                  proxy_next_upstream error timeout http_502 http_503;
                  proxy_connect_timeout 3s;
                  proxy_read_timeout 1d;
                  proxy_send_timeout 1d;
                  proxy_buffering off;
                  proxy_request_buffering off;
                  client_max_body_size 0;
                '';
              };
            };
          };
        };

        systemd = {
          services.fake-gitea-api = {
            wantedBy = [ "multi-user.target" ];
            serviceConfig = {
              ExecStart = "${lib.getExe pkgs.python3} ${./fake_gitea.py} 3001 /var/lib/fake-gitea-api/statuses.jsonl";
              StateDirectory = "fake-gitea-api";
            };
          };

          tmpfiles.rules = [
            "d /var/lib/git 0755 git git"
            "L+ /srv/flake.nix - - - - ${flake}"
          ];
        };
      };

      instance1 = instanceModule;
      instance2 = instanceModule;
    } // topo.nodes;

    testScript = ''
      GIT = "${lib.getExe pkgs.git}"
      S3_ACCESS_KEY_ID = "${s3AccessKeyId}"
      S3_SECRET_ACCESS_KEY = "${s3SecretAccessKey}"
      INSTANCES = {"instance1": instance1, "instance2": instance2}
      ${import ../../harness/prelude.nix { inherit lib; topology = topo; }}
    '' + builtins.readFile ./test.py;
  };
}
