/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.system.gradient-deploy;
  deploysMicrovms = builtins.elem "microvm" cfg.type;

  quoteAttrPathSegment = name: if lib.hasInfix "." name then "\"${name}\"" else name;
  hostSystem = {
    target = "system";
    attribute = "nixosConfigurations.${quoteAttrPathSegment cfg.deployFor}.config.system.build.toplevel";
  };
  runnerForMicrovm = name: {
    target = "microvm ${name}";
    attribute = "nixosConfigurations.${quoteAttrPathSegment name}.config.microvm.declaredRunner";
  };
  targetAttributes = lib.optional (builtins.elem "system" cfg.type) hostSystem
    ++ lib.optionals deploysMicrovms (map runnerForMicrovm (lib.unique cfg.microvm.hostnames));
in {
  imports = [
    (lib.mkRemovedOptionModule [ "system" "gradient-deploy" "websockets" ]
      "The deploy service now always polls the server. Remove this option.")
  ];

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
        description = "Name of the system below `nixosConfigurations` in the flake.";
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
            the end.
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
        type = lib.types.strMatching "https?://.+";
        example = "https://gradient.example.com";
        description = "URL of the Gradient server.";
      };

      apiKeyFile = lib.mkOption {
        type = import ../secret-file-path-type.nix { inherit lib; };
        description = "File containing the API key used to authenticate against the server.";
      };

      task = lib.mkOption {
        type = lib.types.str;
        example = "my-project/my-task";
        description = "Task to deploy from, as `<project>/<task>`.";
      };

      branch = lib.mkOption {
        type = lib.types.strMatching "[^[:space:]]+";
        default = "main";
        example = "production";
        description = ''
          Branch to deploy from, without `refs/heads/`. Machines never install runs of pull
          requests, tags or other branches.
        '';
      };

      waitForBuild = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether to wait for an evaluation or build in progress. Both choices can install the
          latest completed build first. Waiting has no time limit. systemd can skip the next timer
          run while a run is in progress.
        '';
      };

      pollIntervalSec = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        example = 300;
        description = "Seconds between two checks while the service waits.";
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
    warnings = lib.optional (lib.hasPrefix "http://" cfg.server)
      "system.gradient-deploy.server uses http://. The API key and the store paths to install then travel over the network without encryption. Use https:// except in tests.";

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
      (pkgs.writeShellScriptBin "gradient-update" ''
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
        after = [ "network-online.target" ];
        wants = [ "network-online.target" ];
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
          DEPLOY_TARGETS = builtins.toJSON targetAttributes;
          GRADIENT_API_URL = "${lib.removeSuffix "/" cfg.server}/api/v1";
          GRADIENT_DEPLOY_BRANCH = cfg.branch;
          GRADIENT_MICROVM_DEPLOY_RETRIES = toString cfg.microvm.deployRetries;
          GRADIENT_MICROVM_RETRY_DELAY_SEC = toString cfg.microvm.retryDelaySec;
          GRADIENT_MICROVM_STATE_DIR = cfg.microvm.stateDir;
          GRADIENT_POLL_INTERVAL_SEC = toString cfg.pollIntervalSec;
          GRADIENT_TASK = cfg.task;
          GRADIENT_WAIT_FOR_BUILD = if cfg.waitForBuild then "1" else "0";
        };

        path = with pkgs; [
          coreutils
          curl
          gnutar
          gzip
          jq
          xz.bin
          config.nix.package.out
        ];

        serviceConfig = {
          Type = "oneshot";
          User = "root";
          Group = "root";
          LoadCredential = [ "gradient_api_key:${cfg.apiKeyFile}" ];
          StateDirectory = "gradient-deploy";
          StateDirectoryMode = "0700";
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
