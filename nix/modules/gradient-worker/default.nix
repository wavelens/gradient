/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.services.gradient.worker;
  inherit (cfg) exec;

  compileCacheEnabled = cfg.build.compileCacheDir != null;
  leftoverFilesFolder = "${cfg.build.compileCacheDir}/leftover";

  sharedWorkerModule = import ./options-assertions-environment.nix { inherit lib pkgs cfg; };
in {
  disabledModules = [ "services/continuous-integration/gradient/worker.nix" ];

  imports = [
    { options.services.gradient.worker = sharedWorkerModule.options; }
    ./options.nix
    ./exec-vm.nix
    ./exec-host.nix
    ./gradient-worker-private-network-filter.nix
    ./reverse-proxy.nix
    (lib.mkRemovedOptionModule [ "services" "gradient" "worker" "exec" "noSwap" ] "Swap is off by default now. Set `services.gradient.worker.exec.useSwap` to let guest and worker services use swap.")
  ];

  config = lib.mkIf cfg.enable {
    assertions = sharedWorkerModule.assertions ++ [
      {
        assertion = config.systemd.services.gradient-worker.enable -> cfg.serverUrl != null || cfg.discoverable;
        message = "services.gradient.worker: serverUrl unset without discoverable, set either to connect to a server";
      }
    ];

    systemd = {
      tmpfiles.settings."10-gradient" = {
        "/nix/var/log/nix/drvs".e.age = "30d";
        ${cfg.baseDir}.d = {
          user = "gradient-worker";
          group = "gradient-worker";
          mode = "0750";
        };
      } // lib.optionalAttrs (cfg.gcrootsDir != "") {
        ${cfg.gcrootsDir}.d = {
          user = "gradient-worker";
          group = "gradient-worker";
          mode = "0755";
        };
      } // lib.optionalAttrs (cfg.log.traceDir != null) {
        ${cfg.log.traceDir}.d = {
          user = "gradient-worker";
          group = "gradient-worker";
          mode = "0750";
        };
      } // lib.optionalAttrs compileCacheEnabled {
        ${cfg.build.compileCacheDir}.d = {
          user = "gradient-worker";
          group = "gradient-worker";
          mode = "0711";
        };
        # Cargo hard-links its output files. A removed link changes the ctime of the others,
        # and with ctime systemd would keep them until the next run.
        ${leftoverFilesFolder}.e.age = "mM:0";
      };

      timers.gradient-worker-remove-leftover-files = lib.mkIf compileCacheEnabled {
        wantedBy = [ "timers.target" ];
        timerConfig.OnCalendar = "hourly";
      };

      services = {
        gradient-worker-remove-leftover-files = lib.mkIf compileCacheEnabled {
          description = "Delete compiler files left by killed builds";
          serviceConfig = {
            Type = "oneshot";
            ExecStart = "${config.systemd.package}/bin/systemd-tmpfiles --clean --prefix=${leftoverFilesFolder}";
          };
        };

        nix-daemon.serviceConfig = {
          Delegate = lib.mkIf cfg.build.metrics true;
          OOMScoreAdjust = lib.mkIf (cfg.build.oomScoreAdjust != null) (
            lib.mkDefault cfg.build.oomScoreAdjust
          );
        };

        gradient-worker = let
          formatPortEntry = entry:
            if lib.isList entry then lib.concatMapStringsSep "-" toString entry else toString entry;

          workerEnvironment = lib.optionalAttrs (cfg.peersFile != null) {
            GRADIENT_WORKER_PEERS_FILE = "%d/gradient_worker_peers";
          } // lib.optionalAttrs (cfg.acceptedServerTokensFile != null) {
            GRADIENT_WORKER_ACCEPTED_SERVER_TOKENS_FILE = "%d/gradient_worker_accepted_server_tokens";
          } // lib.optionalAttrs (cfg.capabilities.exec && !exec.runWithoutVm) {
            GRADIENT_WORKER_EXEC_IMAGE = "${exec.image}";
            GRADIENT_WORKER_EXEC_DEVICES = builtins.toJSON exec.devices;
            GRADIENT_WORKER_EXEC_MOUNTS = builtins.toJSON exec.mounts;
            GRADIENT_WORKER_EXEC_VIRTIOFSD_BIN = lib.getExe cfg.packages.virtiofsd;
          } // lib.optionalAttrs (cfg.capabilities.exec && exec.sops.keyFile != null) {
            GRADIENT_WORKER_EXEC_SOPS_KEY_FILE = "%d/gradient_worker_exec_sops_key";
          } // lib.optionalAttrs (cfg.capabilities.exec && exec.allow.ports != null) {
            GRADIENT_WORKER_EXEC_ALLOW_PORTS = lib.concatMapStringsSep "," formatPortEntry exec.allow.ports;
          } // lib.optionalAttrs (cfg.build.cgroup != null) {
            GRADIENT_WORKER_BUILD_CGROUP = cfg.build.cgroup;
          } // lib.optionalAttrs compileCacheEnabled {
            GRADIENT_WORKER_BUILD_COMPILE_CACHE_DIR = cfg.build.compileCacheDir;
          } // sharedWorkerModule.environment;
        in {
          wantedBy = [ "multi-user.target" ];
          after = [ "network.target" "nix-daemon.socket" "nix-daemon.service" ];
          path = [
            cfg.packages.git
            cfg.packages.ssh
          ];

          serviceConfig = {
            Type = "notify";
            ExecStart = sharedWorkerModule.workerExecutablePath workerEnvironment;
            ExecReload = lib.mkIf cfg.capabilities.exec "${pkgs.coreutils}/bin/kill -HUP $MAINPID";
            User = "gradient-worker";
            Group = "gradient-worker";
            UMask = "0027";
            CapabilityBoundingSet = "";
            LockPersonality = true;
            NoNewPrivileges = true;
            PrivateTmp = true;
            ProtectControlGroups = true;
            ProtectHome = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectProc = "invisible";
            ProtectSystem = "strict";
            ReadWritePaths = [ cfg.baseDir ]
              ++ lib.optional (cfg.gcrootsDir != "") cfg.gcrootsDir
              ++ lib.optional (cfg.log.traceDir != null) cfg.log.traceDir
              ++ lib.optional compileCacheEnabled cfg.build.compileCacheDir;
            Restart = "on-failure";
            RestartSec = 10;
            KillMode = "mixed";
            OOMPolicy = "continue";
            LimitNOFILE = 65535;
            MemorySwapMax = lib.mkIf (cfg.capabilities.exec && !exec.useSwap) 0;
            RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_NETLINK" "AF_UNIX" ];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
            SystemCallArchitectures = "native";
            SystemCallFilter = [ "@system-service" ];
            WorkingDirectory = cfg.baseDir;
            LoadCredential = lib.optionals (cfg.peersFile != null) [
              "gradient_worker_peers:${cfg.peersFile}"
            ] ++ lib.optionals (cfg.acceptedServerTokensFile != null) [
              "gradient_worker_accepted_server_tokens:${cfg.acceptedServerTokensFile}"
            ] ++ lib.optionals (cfg.capabilities.exec && exec.sops.keyFile != null) [
              "gradient_worker_exec_sops_key:${exec.sops.keyFile}"
            ];
          };

          environment = workerEnvironment;
        };
      };
    };

    nix = {
      package = lib.mkIf (cfg.build.metrics || cfg.capabilities.eval) (lib.mkDefault pkgs.gradient-nix);
      settings = {
        trusted-users = [ "gradient-worker" ];
        use-cgroups = lib.mkIf cfg.build.metrics true;
        experimental-features = [
          "nix-command"
          "flakes"
          "ca-derivations"
          "git-hashing"
        ] ++ lib.optional cfg.build.metrics "cgroups";
      };
    };

    users = {
      groups.gradient-worker = { };
      users.gradient-worker = {
        description = "Gradient Worker user";
        isSystemUser = true;
        group = "gradient-worker";
      };
    };
  };
}
