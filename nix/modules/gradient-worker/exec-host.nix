/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.services.gradient.worker;

  agentCommand = name: command: pkgs.writeShellScriptBin name ''
    exec ${lib.getExe' cfg.packages.guestAgent "gradient-guest-agent"} ${command} "$@"
  '';
in {
  config = lib.mkIf (cfg.enable && cfg.capabilities.exec && cfg.exec.runWithoutVm) {
    security.polkit = {
      enable = true;
      extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (action.id == "org.freedesktop.systemd1.manage-units" &&
              subject.user == "gradient-worker" &&
              ["start", "stop"].indexOf(action.lookup("verb")) >= 0 &&
              /^gradient-host-agent@[0-9a-f]{32}\.(service|socket)$/.test(action.lookup("unit") || "")) {
            return polkit.Result.YES;
          }
        });
      '';
    };

    users = {
      groups.gradient-exec = { };
      users.gradient-exec = {
        description = "User for Gradient exec jobs on the worker host";
        isSystemUser = true;
        group = "gradient-exec";
      };
    };

    systemd = {
      tmpfiles.settings."10-gradient-exec-without-vm" = {
        "/var/lib/gradient-host-agent"."R!" = { };
        "${cfg.baseDir}/host-agent-sources".d = {
          user = "gradient-worker";
          group = "gradient-exec";
          mode = "2750";
        };
        "${cfg.baseDir}/host-agent-outputs".d = {
          user = "gradient-worker";
          group = "gradient-worker";
          mode = "0750";
        };
      };

      sockets."gradient-host-agent@" = {
        description = "Socket for Gradient execution job %i on a worker host";
        partOf = [ "gradient-host-agent@%i.service" ];
        socketConfig = {
          ListenStream = "/run/gradient-host-agent/%i.sock";
          SocketUser = "gradient-worker";
          SocketMode = "0600";
          RemoveOnStop = true;
          ExecStopPost = "${pkgs.coreutils}/bin/rm -rf %S/gradient-host-agent/%i";
        };
      };

      services."gradient-host-agent@" = {
        description = "Gradient exec job %i on the worker host";
        requires = [ "gradient-host-agent@%i.socket" ];
        after = [ "gradient-host-agent@%i.socket" ];
        path = [
          (agentCommand "gradient-phase" "phase")
          (agentCommand "gradient-upload" "upload")
          pkgs.gradient-cli
          pkgs.bash
          pkgs.util-linux
          pkgs.git
          config.nix.package
          "/run/current-system/sw"
        ];
        environment.NIX_REMOTE = "daemon";
        unitConfig.CollectMode = "inactive-or-failed";
        serviceConfig = {
          ExecStart = lib.getExe' cfg.packages.guestAgent "gradient-guest-agent";
          User = "gradient-exec";
          Group = "gradient-exec";
          UMask = "0077";
          RuntimeDirectory = "gradient-host-agent/%i";
          RuntimeDirectoryMode = "0700";
          StateDirectory = [ "gradient-host-agent/%i/work" "gradient-host-agent/%i/home" ];
          StateDirectoryMode = "0700";
          BindPaths = [
            "%t/gradient-host-agent/%i:/run/gradient"
            "%S/gradient-host-agent/%i/work:/work"
            "%S/gradient-host-agent/%i/home:/home/gradient"
          ];
          BindReadOnlyPaths = [ "${cfg.baseDir}/host-agent-sources/%i:/run/gradient-work-source" ];
          KillMode = "control-group";
          MemoryMax = lib.mkDefault "80%";
          OOMPolicy = "continue";
          NoNewPrivileges = true;
          PrivateTmp = true;
          ProtectHome = "tmpfs";
          ProtectProc = "invisible";
          ProtectSystem = "strict";
          TemporaryFileSystem = "/dev/shm:mode=1777";
        };
      };
    };
  };
}
