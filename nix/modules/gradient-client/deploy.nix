/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.system.gradient-deploy;
  deploysMicrovms = builtins.elem "microvm" cfg.type;
  noRestartExitStatus = 3;

  apiUrl = "${cfg.server}/api/v1";

  liveUrl = let
    host = lib.removePrefix "http://" (lib.removePrefix "https://" cfg.server);
    scheme = if lib.hasPrefix "https://" cfg.server then "wss" else "ws";
  in "${scheme}://${host}/api/v1/tasks/${cfg.task}/live";

  systemPathRegex = "^/nix/store/[a-z0-9]{32}-nixos-system-${cfg.deployFor}-[0-9]{2}\\.[0-9]{2}(\\.[0-9]{8}\\.[a-f0-9]+)?$";
in {
  options = {
    system.gradient-deploy = {
      enable = lib.mkEnableOption "pull deployments from Gradient";
      type = lib.mkOption {
        type = let
          target = lib.types.enum [ "system" "microvm" ];
        in lib.types.coercedTo target lib.singleton (lib.types.listOf target);
        default = [ "system" ];
        example = [ "system" "microvm" ];
        description = "Deployment target: the host system, imperative MicroVMs on this host, or both.";
      };

      deployFor = lib.mkOption {
        type = lib.types.str;
        default = config.networking.hostName;
        defaultText = lib.literalExpression "config.networking.hostName";
        example = "my-server";
        description = "Name of the system configuration to deploy.";
      };

      microvm = {
        hostnames = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ ];
          example = [ "guest" "worker" ];
          description = ''
            Hostnames of imperative MicroVMs to deploy. Each hostname must also be the name of its
            NixOS configuration and the MicroVM's host-side state directory.
          '';
        };

        stateDir = lib.mkOption {
          type = lib.types.str;
          default = "/var/lib/microvms";
          example = "/var/lib/microvms";
          description = "Host-side microvm.nix state directory.";
        };

        deployRetries = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 3;
          description = ''
            Retry count for a failed MicroVM deployment. The service can skip MicroVMs that still
            fail after the last retry. The service can then deploy the remaining targets and fail at
            the end without a restart.
          '';
        };

        retryDelaySec = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 120;
          description = ''
            Number of seconds to wait before each retry of a failed MicroVM deployment. This pause
            can give recovery time. A just-restarted MicroVM can need that time to recover. An
            example is a MicroVM with the substituter or network for the next deployment.
          '';
        };
      };

      server = lib.mkOption {
        type = lib.types.str;
        example = "https://gradient.example.com";
        description = "URL of the Gradient server.";
      };

      apiKeyFile = lib.mkOption {
        type = lib.types.str;
        description = "File containing the API key used to authenticate against the server.";
      };

      task = lib.mkOption {
        type = lib.types.str;
        example = "my-project/my-task";
        description = "Task to deploy from, as `<project>/<task>`.";
      };

      waitForBuild = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether to wait for an in-flight evaluation to produce a deployable build instead of
          giving up while the newest commit is still in CI.

          Waiting ends once the deployment is built, the evaluation or build has failed, or the
          target already runs the evaluated system. None of these outcomes fails the unit.
          {option}`system.gradient-deploy.websockets` controls how progress is observed. Waiting
          is unbounded, and systemd skips the next trigger while a run is still going.
        '';
      };

      websockets = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether to follow the task's WebSocket while waiting instead of polling. Disable it when
          the connection to the server cannot carry a WebSocket upgrade. The service then polls
          every {option}`system.gradient-deploy.pollIntervalSec`. Only used with
          {option}`system.gradient-deploy.waitForBuild`.
        '';
      };

      pollIntervalSec = lib.mkOption {
        type = lib.types.int;
        default = 60;
        example = 300;
        description = ''
          Seconds between checks while waiting with {option}`system.gradient-deploy.websockets`
          disabled.
        '';
      };

      trustedUsers = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "alice" ];
        description = "Users who can run `gradient-update` without root. Polkit rules grant those users permission to start `gradient-deploy.service` and nothing else.";
      };

      dates = lib.mkOption {
        type = lib.types.str;
        default = "04:00";
        example = "daily";
        description = ''
          How often or when the deployment runs, in the format described in
          {manpage}`systemd.time(7)`.
        '';
      };

      randomizedDelaySec = lib.mkOption {
        type = lib.types.str;
        default = "0";
        example = "45min";
        description = ''
          Maximum random delay before each deployment, as a time span in the format described in
          {manpage}`systemd.time(7)`.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.type != [ ];
        message = "Add at least one entry to `system.gradient-deploy.type`.";
      }
      {
        assertion = !deploysMicrovms || cfg.microvm.hostnames != [ ];
        message = "MicroVM deployment requires at least one system.gradient-deploy.microvm.hostnames entry";
      }
      {
        assertion = !deploysMicrovms || lib.hasPrefix "/" cfg.microvm.stateDir;
        message = "MicroVM deployment requires an absolute stateDir";
      }
    ];

    environment.systemPackages = [
      (pkgs.writeScriptBin "gradient-update" ''
        systemctl start -v gradient-deploy.service
      '')
    ];

    security.polkit = lib.mkIf (cfg.trustedUsers != [ ]) {
      enable = true;
      extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (action.id == "org.freedesktop.systemd1.manage-units" &&
              action.lookup("unit") == "gradient-deploy.service" &&
              action.lookup("verb") == "start" &&
              ${builtins.toJSON (lib.unique cfg.trustedUsers)}.indexOf(subject.user) >= 0) {
            return polkit.Result.YES;
          }
        });
      '';
    };

    systemd = {
      services.gradient-deploy = {
        description = "Gradient Deployment Service";
        after = [ "network.target" ];
        wants = [ "network.target" ];
        startAt = cfg.dates;
        restartIfChanged = false;
        unitConfig.X-StopOnRemoval = false;
        environment = {
          inherit (config.environment.sessionVariables) NIX_PATH;
          HOME = "/root";
          GRADIENT_API_KEY = "%d/gradient_api_key";
        }
        // config.nix.envVars
        // config.networking.proxy.envVars
        // {
          GRADIENT_API_URL = apiUrl;
          GRADIENT_DEPLOY_FOR = cfg.deployFor;
          GRADIENT_DEPLOY_TYPES = lib.concatStringsSep " " (lib.unique cfg.type);
          GRADIENT_LIVE_URL = liveUrl;
          GRADIENT_MICROVM_DEPLOY_RETRIES = toString cfg.microvm.deployRetries;
          GRADIENT_MICROVM_HOSTNAMES = builtins.toJSON (lib.unique cfg.microvm.hostnames);
          GRADIENT_MICROVM_RETRY_DELAY_SEC = toString cfg.microvm.retryDelaySec;
          GRADIENT_MICROVM_STATE_DIR = cfg.microvm.stateDir;
          GRADIENT_NO_RESTART_EXIT_STATUS = toString noRestartExitStatus;
          GRADIENT_POLL_INTERVAL_SEC = toString cfg.pollIntervalSec;
          GRADIENT_SYSTEM_PATH_REGEX = systemPathRegex;
          GRADIENT_TASK = cfg.task;
          GRADIENT_WAIT_FOR_BUILD = if cfg.waitForBuild then "1" else "0";
          GRADIENT_WEBSOCKETS = if cfg.websockets then "1" else "0";
        };

        path = with pkgs; [
          coreutils
          curl
          gnutar
          gzip
          jq
          xz.bin
        ] ++ lib.optional (cfg.waitForBuild && cfg.websockets) pkgs.websocat
        ++ [
          config.nix.package.out
        ];

        serviceConfig = {
          Type = "oneshot";
          Restart = "on-failure";
          RestartSec = 10;
          RestartPreventExitStatus = noRestartExitStatus;
          User = "root";
          Group = "root";
          LoadCredential = [ "gradient_api_key:${cfg.apiKeyFile}" ];
          TimeoutStartSec = lib.mkIf cfg.waitForBuild "infinity";
        };

        script = builtins.readFile ./deploy.sh;
      };

      timers.gradient-deploy = {
        description = "Timer for Gradient Deployment Service";
        timerConfig = {
          RandomizedDelaySec = cfg.randomizedDelaySec;
          Persistent = true;
        };
      };
    };
  };
}
