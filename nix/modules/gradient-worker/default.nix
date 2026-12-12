/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, options, ... }: let
  cfg = config.services.gradient.worker;
  exec = cfg.exec;

  sharedWorkerOptionsModule = import ./options-assertions-environment.nix { inherit lib pkgs cfg; };

  execOptionsSet = lib.any (option: option.highestPrio < (lib.mkOptionDefault null).priority)
    (lib.collect lib.isOption options.services.gradient.worker.exec);

  formatAllowPortEntry = entry:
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
    GRADIENT_WORKER_EXEC_ALLOW_PORTS = lib.concatMapStringsSep "," formatAllowPortEntry exec.allow.ports;
  } // lib.optionalAttrs (cfg.build.cgroup != null) {
    GRADIENT_WORKER_BUILD_CGROUP = cfg.build.cgroup;
  } // sharedWorkerOptionsModule.environment;
in {
  disabledModules = [ "services/continuous-integration/gradient/worker.nix" ];

  imports = [
    { options.services.gradient.worker = sharedWorkerOptionsModule.options; }
    ./options.nix
    ./exec-vm.nix
    ./exec-host.nix
    ./reverse-proxy.nix
  ];

  config = lib.mkIf cfg.enable {
    assertions = sharedWorkerOptionsModule.assertions ++ [
      {
        assertion = config.systemd.services.gradient-worker.enable -> cfg.serverUrl != null || cfg.discoverable;
        message = "services.gradient.worker: serverUrl unset without discoverable, set either to connect to a server";
      }
      {
        assertion = execOptionsSet -> cfg.capabilities.exec;
        message = "The services.gradient.worker.exec options depend on capabilities.exec. Enable capabilities.exec or unset services.gradient.worker.exec.";
      }
    ];

    systemd = {
      tmpfiles.settings."10-gradient" = {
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
      };

      slices = lib.mkIf cfg.exec.noSwap {
        gradient-guests.sliceConfig.MemorySwapMax = 0;
      };

      services = {
        nix-daemon.serviceConfig = {
          Delegate = lib.mkIf cfg.build.metrics true;
          OOMScoreAdjust = lib.mkIf (cfg.build.oomScoreAdjust != null) (
            lib.mkDefault cfg.build.oomScoreAdjust
          );
        };

        gradient-worker = {
          wantedBy = [ "multi-user.target" ];
          after = [ "network.target" "nix-daemon.socket" "nix-daemon.service" ];
          path = [
            cfg.packages.git
            cfg.packages.ssh
          ];

          serviceConfig = {
            Type = "notify";
            ExecStart = sharedWorkerOptionsModule.workerExecutablePath workerEnvironment;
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
              ++ lib.optional (cfg.log.traceDir != null) cfg.log.traceDir;
            Restart = "on-failure";
            RestartSec = 10;
            KillMode = "mixed";
            LimitNOFILE = 65535;
            MemorySwapMax = lib.mkIf cfg.exec.noSwap 0;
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
