/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ self, pkgs, ... }: let
  inherit (pkgs) lib;

  nixpkgsTarball = import ../../harness/nixpkgs-tarball.nix { inherit pkgs; inherit (self.inputs) nixpkgs; };
  programs = import ./apps.nix { inherit pkgs; };
  gradientPackages = self.packages.x86_64-linux;

  tarball = name: source: pkgs.runCommand "${name}.tar.gz" { } ''
    tar -C ${source} --transform 's,^\.,${name},S' --sort=name --mtime=@1 \
      --owner=0 --group=0 --numeric-owner -czf $out .
  '';

  hostTrainer = (self.inputs.nixpkgs.lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      ../../../modules/guest.nix
      ./trainer.nix
      {
        gradient.guest.package = gradientPackages.gradient.guest;
        nixpkgs.overlays = [ (_: _: { gradient-cli = gradientPackages.gradient-cli; }) ];
      }
    ];
  }).config;

  # The test repository builds the image again with the agent from a tarball, so the upstream
  # cache needs the direct inputs of every derivation that depends on the agent or the CLI.
  trainerBuildInputs = let
    c = hostTrainer;
    agentDependent = [
      c.system.build.toplevel
      c.system.build.gradientGuest
      c.system.build.gradientGuestStore
      c.system.build.gradientGuestStore.closure
      c.system.path
      c.system.build.etc
      c.environment.etc."systemd/system".source
      c.environment.etc."systemd/user".source
      c.environment.etc."dbus-1".source
      c.systemd.units."gradient-guest-agent.service".unit
      c.systemd.units."dbus-broker.service".unit
      c.systemd.user.units."dbus-broker.service".unit
    ] ++ lib.filter (p: lib.elem (p.name or "") [ "gradient-phase" "gradient-upload" ]) c.environment.systemPackages;
  in pkgs.writeText "trainer-build-inputs" (builtins.toJSON [
    (map (drv: drv.drvAttrs) agentDependent)
    c.system.activationScripts.script
  ]);
  workerToken = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
  workerIds = {
    stopper = "a0000000-0000-0000-0000-000000000011";
    keeper = "a0000000-0000-0000-0000-000000000012";
  };
  guestSubnets = {
    stopper = "10.233.0.0";
    keeper = "10.234.0.0";
  };
  guestIpv6SubnetsByWorkerNode.stopper = "fd00:ec2:6::/64";
  restartAgentPort = 5999;

  guestImage = self.lib.mkWorkerImage {
    modules = [
      ({ pkgs, ... }: let
        restartAgent = pkgs.writeShellScript "restart-agent" ''
          ${pkgs.systemd}/bin/systemctl restart gradient-guest-agent
          echo restarted
        '';
      in {
        # Catch missing CA schema initialization in the read-only guest store image.
        nix.settings.extra-experimental-features = [ "ca-derivations" ];
        services.journald.settings.Journal = {
          ForwardToConsole = true;
          TTYPath = "/dev/ttyS0";
        };
        gradient.guest = {
          cpus = 1;
          memoryMb = 500;
          preScript = ''
            ${pkgs.systemd}/bin/systemd-run --unit=gradient-test-agent-restart \
              ${pkgs.socat}/bin/socat -U VSOCK-LISTEN:${toString restartAgentPort} EXEC:${restartAgent}
          '';
        };
      })
    ];
  };

  sopsFixtures = ../../../../backend/gradient-sops/tests/fixtures;
  ageRecipient = lib.fileContents "${sopsFixtures}/ed25519.age-recipient";
  clashSops = pkgs.runCommand "clash.yaml" { nativeBuildInputs = [ pkgs.sops ]; } ''
    export HOME=$TMPDIR
    printf 'clash-key: clash-value-1\n' > plain.yaml
    sops encrypt --age ${ageRecipient} --input-type yaml --output-type yaml plain.yaml > $out
  '';

  secretFile = text: {
    mode = "0600";
    user = "gradient";
    group = "gradient";
    inherit text;
  };

  execWorker = { name, peer, label, maxPreWarm, stopGuestsWithWorker, memorySize ? 4096, sops ? { }, customImages ? false }: { nodes, pkgs, lib, ... }: {
    imports = [ ../../../modules/gradient-worker ];

    virtualisation = {
      cores = 4;
      inherit memorySize;
      diskSize = 8192;
      writableStore = true;
      writableStoreUseTmpfs = false;
      additionalPaths = [ hostTrainer.system.build.toplevel trainerBuildInputs ];
    };

    networking = {
      nameservers = [ nodes.server.networking.primaryIPAddress ];
      useDHCP = false;
      interfaces.eth1.ipv4.routes = [{
        address = guestSubnets.${peer};
        prefixLength = 16;
        via = nodes.${peer}.networking.primaryIPAddress;
      }];
    };
    nix.settings.substituters = lib.mkForce [ ];
    users.users.repo-owner = {
      isNormalUser = true;
      uid = 1000;
    };
    systemd.tmpfiles.rules = [
      "d /srv/repos 0755 repo-owner users"
      "f /srv/repos/root-file 0644 root root"
    ];
    environment = {
      systemPackages = [ pkgs.curl pkgs.jq pkgs.socat ];

      etc."gradient/secrets/worker_peers" = {
        mode = "0600";
        user = "gradient-worker";
        group = "gradient-worker";
        text = "*:${workerToken}";
      };
    };

    services.gradient.worker = {
      enable = true;
      serverUrl = "ws://server/proto";
      id = workerIds.${name};
      zone = "lab";
      peersFile = "/etc/gradient/secrets/worker_peers";
      capabilities = {
        eval = true;
        build = true;
        exec = true;
      };
      exec = {
        image = guestImage;
        preWarm = 1;
        labels = [ label "pair" ];
        subnet = {
          v4 = "${guestSubnets.${name}}/16";
          v6 = guestIpv6SubnetsByWorkerNode.${name} or null;
        };
        guestCpus = 32;
        guestDiskMb = 131072;
        inherit maxPreWarm stopGuestsWithWorker sops;
        mounts = [
          { name = "scratch"; path = "/srv/scratch"; projects = "all"; perJob = true; }
          { name = "repos"; path = "/srv/repos"; projects = "all"; }
        ];
        allow = {
          network = true;
          ssh = true;
          retries = 1;
          nodes = 2;
          mounts = [ "scratch" "repos" ];
          inherit customImages;
          blockedGlobalIPv6Networks = lib.mkIf (guestIpv6SubnetsByWorkerNode ? ${name}) [ "2001:db8:1::/64" ];
          allowedPrivateNetworks = [
            "${guestSubnets.${peer}}/16"
            "${nodes.server.networking.primaryIPAddress}/32"
          ];
        };
      };
    };
  };
in {
  value = pkgs.testers.runNixOSTest ({ pkgs, lib, ... }: {
    name = "gradient-exec";
    globalTimeout = 3600;

    defaults.documentation.enable = false;

    nodes = {
      server = { config, pkgs, lib, ... }: {
        imports = [ ../../../modules/gradient.nix ];

        virtualisation = {
          cores = 2;
          memorySize = 3072;
          diskSize = 16384;
          writableStore = true;
          additionalPaths = lib.attrValues programs ++ [ trainerBuildInputs ];
        };

        networking = {
          firewall.enable = false;
          hosts."127.0.0.1" = [ "gradient.local" ];
        };

        nix.settings.substituters = lib.mkForce [ ];
        environment = {
          systemPackages = [ pkgs.git pkgs.curl pkgs.jq pkgs.openssh ];

          etc = {
            "gradient/secrets/admin_password" = secretFile "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";
            "gradient/secrets/worker_token" = secretFile workerToken;
            "gradient/secrets/main_cache_key" = secretFile "22yRW7p/hxuPRWJh9pcfGH0oXPk2MFUuG0wIA1rfq1BvDbvMqzMZS+er/BE8ucbxNSG5KZ8B0ELO4TJal8mZlw==";
            "gradient/secrets/project_ssh_key" = secretFile (builtins.readFile "${sopsFixtures}/ed25519");
            "gradient/secrets/api_token" = secretFile "api-token-value-1";
            "gradient/secrets/upstream_key" = {
              mode = "0600";
              text = "file-upstream-1:eZPukjHYgRpJ+hLlnUgG+qpi/k4QMTr3bd4ftngZJwkIXutyHrlDclZGwczy+IKCAt82HkKrDtM16u9HR9uzkQ==";
            };
            "gitconfig".text = ''
              [safe]
                directory = *
            '';
          };
        };

        services = {
          postgresql.package = pkgs.postgresql_19;
          gradient = {
            enable = true;
            reverseProxy.nginx.enable = true;
            postgres.enable = true;
            domain = "gradient.local";
            useTls = false;
            proto.public = true;
            outbound.allowedNonPublicNetworkTargets = [ "server" ];
            ssh.enable = true;
            secrets = {
              jwtFile = toString (pkgs.writeText "jwtSecret" "b68a8eaa8ebcff23ebaba1bd74ecb8a2eb7ba959570ff8842f148207524c7b8d731d7a1998584105e951599221f9dcd20e41223be17275ca70ab6f7e6ecafa8d4");
              cryptFile = toString (pkgs.writeText "cryptSecret" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK");
            };

            state = {
              users.admin = {
                email = "admin@example.com";
                password_file = "/etc/gradient/secrets/admin_password";
                superuser = true;
              };

              projects.project = {
                private_key_file = "/etc/gradient/secrets/project_ssh_key";
                created_by = "admin";
                secret_files.api-token = "/etc/gradient/secrets/api_token";
              };

              tasks = {
                task = {
                  project = "project";
                  repository = "git://server/test";
                  wildcard = [ "apps.x86_64-linux.*" ];
                  created_by = "admin";
                  exec_enabled = true;
                  triggers = [{
                    type = "polling";
                    config.interval_secs = 10;
                  }];
                };

                images = {
                  project = "project";
                  repository = "git://server/images?dir=nix";
                  wildcard = [ "apps.x86_64-linux.*" ];
                  created_by = "admin";
                  exec_enabled = true;
                  triggers = [{
                    type = "polling";
                    config.interval_secs = 10;
                  }];
                };
              };

              caches.main = {
                signing_key_file = "/etc/gradient/secrets/main_cache_key";
                projects = [ "project" ];
                public = true;
                created_by = "admin";
                upstream_caches = [{
                  type = "external";
                  display_name = "file-upstream";
                  url = "http://server/upstream";
                  public_key = "file-upstream-1:CF7rch65Q3JWRsHM8viCggLfNh5Cqw7TNervR0fbs5E=";
                }];
              };

              workers = lib.mapAttrs (_: id: {
                worker_id = id;
                projects = [ "project" ];
                token_file = "/etc/gradient/secrets/worker_token";
                created_by = "admin";
                enable_exec = true;
              }) workerIds;
            };
          };

          nginx.virtualHosts = {
            "gradient.local" = {
              enableACME = lib.mkForce false;
              forceSSL = lib.mkForce false;
              locations = {
                "/upstream/" = {
                  alias = "/srv/upstream/";
                  extraConfig = "autoindex off;";
                };
                "= /nixpkgs.tar.gz".alias = nixpkgsTarball;
                "= /gradient-guest.tar.gz".alias = tarball "gradient-guest" gradientPackages.gradient.guest;
                "= /gradient-cli.tar.gz".alias = tarball "gradient-cli" gradientPackages.gradient-cli;
              };
            };

            "web.exec.test" = {
              listen = [{ addr = "0.0.0.0"; port = 8080; }];
              locations."/".extraConfig = ''
                default_type text/plain;
                return 200 "served to the guest\n";
              '';
            };
          };

          dnsmasq = {
            enable = true;
            resolveLocalQueries = false;
            settings = {
              no-resolv = true;
              no-hosts = true;
              address = map (name: "/${name}/${config.networking.primaryIPAddress}") [ "web.exec.test" "gradient.local" ];
            };
          };

          gitDaemon = {
            enable = true;
            basePath = "/var/lib/git/";
            exportAll = true;
          };
        };

        systemd.tmpfiles.rules = [
          "d /var/lib/git 0755 git git"
          "d /srv/upstream 0755 nginx nginx"
          "L+ /var/lib/git/flake.nix - - - - ${./flake_repository.nix}"
          "L+ /var/lib/git/flake.lock - - - - ${../e2e/flake_repository.lock}"
          "L+ /var/lib/git/apps.nix - - - - ${./apps.nix}"
          "L+ /var/lib/git/train.yaml - - - - ${sopsFixtures}/secrets.yaml"
          "L+ /var/lib/git/images.nix - - - - ${./images_repository.nix}"
          "L+ /var/lib/git/guest.nix - - - - ${../../../modules/guest.nix}"
          "L+ /var/lib/git/trainer.nix - - - - ${./trainer.nix}"
        ];
      };

      stopper = execWorker {
        name = "stopper";
        peer = "keeper";
        label = "stop";
        maxPreWarm = 2;
        stopGuestsWithWorker = true;
        customImages = true;
        memorySize = 6144;
        sops = {
          files = [
            { path = "${sopsFixtures}/worker.yaml"; projects = "all"; }
            { path = "${clashSops}"; projects = "all"; }
          ];
          keyFile = "${sopsFixtures}/ed25519";
        };
      };
      keeper = execWorker {
        name = "keeper";
        peer = "stopper";
        label = "keep";
        maxPreWarm = 0;
        stopGuestsWithWorker = false;
        memorySize = 5120;
      };
    };

    interactive.nodes = lib.genAttrs [ "server" "stopper" "keeper" ] (_: import ../../modules/debug-host.nix);

    testScript = ''
      GIT = "${lib.getExe pkgs.git}"
      NIXPKGS_HASH = "${self.inputs.nixpkgs.narHash}"
      PROGRAMS = "${lib.concatStringsSep " " (lib.attrValues programs)}"
      TRAINER_INPUTS = "${trainerBuildInputs}"
      AGE_RECIPIENT = "${ageRecipient}"
      STOPPER_ID = "${workerIds.stopper}"
      STOPPER_IPV6_GUEST_SUBNET_CIDR = "${guestIpv6SubnetsByWorkerNode.stopper}"
      RESTART_AGENT_PORT = ${toString restartAgentPort}
    '' + builtins.readFile ./test.py;
  });
}
