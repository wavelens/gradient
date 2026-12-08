/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;

  flake = pkgs.replaceVars ./flake_repository.nix { inherit system; };
  testDerivations = import ./test-derivations.nix { inherit system; };
  storePathWithoutContext = drv: builtins.unsafeDiscardStringContext drv.outPath;

  workerToken = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
  workerIds.worker = "148e9cfb-79aa-48e4-824e-5ee2023b8fb6";

  upstreamCacheSigningKey = "file-upstream-1:eZPukjHYgRpJ+hLlnUgG+qpi/k4QMTr3bd4ftngZJwkIXutyHrlDclZGwczy+IKCAt82HkKrDtM16u9HR9uzkQ==";
  upstreamCachePublicKey = "file-upstream-1:CF7rch65Q3JWRsHM8viCggLfNh5Cqw7TNervR0fbs5E=";

  workerModule = { lib, ... }: {
    imports = [ ../../../modules/gradient-worker ];

    nix.settings = {
      substituters = lib.mkForce [ ];
      sandbox = "relaxed";
    };

    services.gradient.worker = {
      enable = true;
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
in
assert import ../../harness/contract.nix { inherit lib; topology = topo; workers = workerIds; };
{
  value = pkgs.testers.runNixOSTest {
    name = "gradient-nix-store-cache";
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
        imports = [ ../../../modules/gradient.nix ];

        environment.systemPackages = [ pkgs.curl pkgs.git pkgs.jq ];
        nix.gc.automatic = false;

        services = {
          postgresql.package = pkgs.postgresql_19;

          gradient = {
            enable = true;
            domain = "server";
            useTls = false;
            frontend.enable = false;
            postgres.enable = true;
            proto.public = true;
            log.level.default = "debug";
            outbound.allowedNonPublicNetworkTargets = [ "server" "upstream" ];
            storage.backend = "nix-store";

            secrets = {
              jwtFile = toString (pkgs.writeText "jwt-secret" "8f3c0e5b2d7a49e1b6c4f0a3d9e2b7c5a1f8e6d4c2b0a9f7e5d3c1b9a7f5e3d1c9b7a5f3e1d9c7b5a3f1e9d7c5b3a1");
              cryptFile = toString (pkgs.writeText "crypt-secret" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK");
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

              tasks.app = {
                project = "project";
                repository = "git://server/app";
                created_by = "admin";
                triggers = [{
                  type = "polling";
                  active = false;
                  config.interval_secs = 3600;
                }];
              };

              caches.main = {
                signing_key_file = toString (pkgs.writeText "cache-key" "22yRW7p/hxuPRWJh9pcfGH0oXPk2MFUuG0wIA1rfq1BvDbvMqzMZS+er/BE8ucbxNSG5KZ8B0ELO4TJal8mZlw==");
                projects = [ "project" ];
                public = true;
                created_by = "admin";
                upstream_caches = [{
                  type = "external";
                  display_name = "upstream";
                  url = "http://upstream";
                  public_key = upstreamCachePublicKey;
                  never_copy_to_cache = true;
                }];
              };

              workers = lib.mapAttrs (_: id: {
                worker_id = id;
                projects = [ "project" ];
                token_file = toString (pkgs.writeText "worker-token" workerToken);
                created_by = "admin";
              }) topo.upstreamPeers;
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
          "L+ /srv/test-derivations.nix - - - - ${./test-derivations.nix}"
        ];
      };

      upstream = {
        virtualisation.additionalPaths = [ testDerivations.upstreamOnlyDerivation ];
        environment.etc."upstream-key".text = upstreamCacheSigningKey;

        services.nginx = {
          enable = true;
          virtualHosts.upstream = {
            default = true;
            root = "/srv/cache";
          };
        };

        systemd.tmpfiles.rules = [ "d /srv/cache 0755 root root" ];
      };

      client = { pkgs, ... }: {
        environment.systemPackages = [ pkgs.curl ];
        virtualisation.memorySize = 1024;
      };
    } // topo.nodes;

    testScript = { nodes, ... }: ''
      GIT = "${lib.getExe pkgs.git}"
      GCROOTS = "${toString nodes.server.services.gradient.nixStore.gcrootsDir}"
      DEPENDENCY = "${storePathWithoutContext testDerivations.tinyReferencesLargeDerivation.big}"
      DEPENDENT = "${storePathWithoutContext testDerivations.tinyReferencesLargeDerivation.out}"
      UPSTREAM_ONLY = "${storePathWithoutContext testDerivations.upstreamOnlyDerivation}"
      ${import ../../harness/prelude.nix { inherit lib; topology = topo; }}
    '' + builtins.readFile ../standalone/checks.py + builtins.readFile ./test.py;
  };
}
