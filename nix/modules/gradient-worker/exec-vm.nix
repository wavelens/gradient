/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.services.gradient.worker;
  exec = cfg.exec;

  splitCidrSubnet = subnet: let
    parts = lib.splitString "/" subnet;
  in {
    address = lib.head parts;
    prefixLength = lib.toInt (lib.last parts);
  };
  subnetV4 = splitCidrSubnet exec.subnet.v4;
  subnetV4Octets = lib.splitString "." subnetV4.address;
  bridgeV4Address = lib.concatStringsSep "." (lib.init subnetV4Octets ++ [ (toString (lib.toInt (lib.last subnetV4Octets) + 1)) ]);
  subnetV6 = splitCidrSubnet exec.subnet.v6;
  bridgeIpv6Address = if lib.hasSuffix "::" subnetV6.address then subnetV6.address + "1" else lib.removeSuffix "0" subnetV6.address + "1";

  guestDnsForwarder = exec.allow.network && exec.nameservers == [ ];
  hasDevice = source: lib.any (device: device.${source} != null && device.${source} != [ ]) exec.devices;
  renderedRulesetTexts = import ./exec-guest-network-filter-nftables-ruleset-texts.nix {
    inherit lib;
    inherit (exec) bridge;
    inherit (exec.allow) allowedPrivateNetworks blockedGlobalIPv6Networks guestConnectableHostTcpPorts;
    bridgeAddress = bridgeV4Address;
    guestDnsForwarderEnabled = guestDnsForwarder;
    execGuestHasIpv6Address = exec.subnet.v6 != null;
  };
  nftablesServiceLoadsHostFirewall = config.networking.nftables.enable;
  guestNftablesLoadCommand = pkgs.writeShellScript "gradient-guest-nftables-load" ''
    export PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.nftables pkgs.iproute2 pkgs.util-linux ]}
    ${renderedRulesetTexts.reloadGuestNftablesScriptTextKeepingAddressesOfRunningGuests {
      guestTapAddressRecordDirectory = "/run/gradient-guest-tap-addresses";
      guestNetworkFilterNftablesScriptFilePath = pkgs.writeText "gradient-guest-nftables-load.nft" renderedRulesetTexts.atomicNftablesTableReloadScriptKeepingGuestAddressSet;
    }}
  '';
in {
  config = lib.mkIf (cfg.enable && cfg.capabilities.exec && !exec.runWithoutVm && exec.subnet.v4 != null) {
    security.polkit = {
      enable = true;
      extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (action.id == "org.freedesktop.systemd1.manage-units" &&
              subject.user == "gradient-worker" &&
              ["start", "stop"].indexOf(action.lookup("verb")) >= 0 &&
              /^gradient-guest@[0-9a-f]{32}\.service$/.test(action.lookup("unit") || "")) {
            return polkit.Result.YES;
          }
        });
      '';
    };

    users.users.gradient-worker.extraGroups = [ "kvm" ];

    systemd = {
      tmpfiles.rules = map (mount: "d ${mount.path} 0770 gradient-worker gradient-worker -")
        (lib.filter (mount: mount.perJob) exec.mounts);

      services = {
        gradient-worker = {
          path = [ pkgs.iproute2 pkgs.e2fsprogs ] ++ lib.optional (hasDevice "usb") cfg.packages.usbip;
          serviceConfig.ReadWritePaths = map (mount: mount.path) (lib.filter (mount: mount.perJob) exec.mounts);
        };

        usbipd = lib.mkIf (hasDevice "usb") {
          description = "USB/IP server for Gradient exec job devices";
          wantedBy = [ "multi-user.target" ];
          after = [ "network.target" ];
          serviceConfig = {
            ExecStart = "${lib.getExe' cfg.packages.usbip "usbipd"} -4";
            IPAddressAllow = "localhost";
            IPAddressDeny = "any";
            LockPersonality = true;
            MemoryDenyWriteExecute = true;
            NoNewPrivileges = true;
            PrivateTmp = true;
            ProtectHome = true;
            ProtectSystem = "full";
            RestrictAddressFamilies = [ "AF_INET" "AF_UNIX" "AF_NETLINK" ];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            SystemCallArchitectures = "native";
          };
        };

        "gradient-guest@" = {
          description = "Root supervisor for Gradient guest %i";
          path = [ pkgs.iproute2 pkgs.nftables ] ++ lib.optional (hasDevice "usb") cfg.packages.usbip;
          environment = lib.filterAttrs (name: _: lib.hasPrefix "GRADIENT_WORKER_EXEC_" name)
            config.systemd.services.gradient-worker.environment;
          bindsTo = [ "gradient-guest-vm@%i.service" ];
          wants = [ "gradient-guest-nftables.service" ];
          after = [ "gradient-guest-nftables.service" ];
          unitConfig.CollectMode = "inactive-or-failed";
          serviceConfig = {
            ExecStart = "${lib.getExe' cfg.packages.gradient "gradient-worker"} --guest-supervisor ${cfg.baseDir}/guests/%i";
            ExecStopPost = "${lib.getExe' cfg.packages.gradient "gradient-worker"} --release-guest-taps %i";
            # systemd services create `/run/gradient-guests/<guest id>` with owner `root:gradient-worker`
            # and mode `0750`. Supervisor processes use `UMask 0007` for the sockets and `console.log`
            # in that directory. The worker and cloud-hypervisor can connect to the sockets but
            # cannot add or replace files.
            RuntimeDirectory = "gradient-guests/%i";
            RuntimeDirectoryMode = "0750";
            Group = "gradient-worker";
            UMask = "0007";
            KillMode = "control-group";
            Slice = "gradient-guests.slice";
            NoNewPrivileges = true;
            LockPersonality = true;
            ProtectClock = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
          };
        };

        gradient-guest-nftables = {
          description = "nftables tables that isolate Gradient guest networks";
          wantedBy = [ "multi-user.target" ] ++ lib.optional nftablesServiceLoadsHostFirewall "nftables.service";
          after = lib.optional nftablesServiceLoadsHostFirewall "nftables.service";
          partOf = lib.optional nftablesServiceLoadsHostFirewall "nftables.service";
          reloadIfChanged = true;
          unitConfig = lib.mkIf nftablesServiceLoadsHostFirewall { ReloadPropagatedFrom = "nftables.service"; };
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            RuntimeDirectory = "gradient-guest-tap-addresses";
            RuntimeDirectoryMode = "0700";
            RuntimeDirectoryPreserve = true;
            ExecStart = guestNftablesLoadCommand;
            ExecReload = guestNftablesLoadCommand;
          };
        };

        nftables = lib.mkIf (nftablesServiceLoadsHostFirewall && exec.allow.network) {
          serviceConfig = let
            guestNftablesReloadCommandsOnHostFirewallStartStop = [ "-${lib.getExe' pkgs.coreutils "timeout"} 10 ${guestNftablesLoadCommand}" ];
          in {
            ExecStartPost = lib.mkAfter guestNftablesReloadCommandsOnHostFirewallStartStop;
            ExecStopPost = guestNftablesReloadCommandsOnHostFirewallStartStop;
          };
        };

        "gradient-guest-vm@" = {
          description = "Unprivileged cloud-hypervisor for Gradient guest %i";
          bindsTo = [ "gradient-guest@%i.service" ];
          after = [ "gradient-guest@%i.service" ];
          unitConfig.CollectMode = "inactive-or-failed";
          serviceConfig = {
            ExecStart = "${lib.getExe' cfg.packages.cloudHypervisor "cloud-hypervisor"} --api-socket path=${cfg.baseDir}/guests/%i/api.sock";
            User = "gradient-worker";
            Group = "gradient-worker";
            SupplementaryGroups = [ "kvm" ];
            UMask = "0007";
            LimitMEMLOCK = "infinity";
            KillMode = "control-group";
            Slice = "gradient-guests.slice";
            CapabilityBoundingSet = "";
            NoNewPrivileges = true;
            DevicePolicy = "closed";
            DeviceAllow = [ "/dev/kvm rw" "/dev/net/tun rw" "/dev/vfio/vfio rw" "char-vfio rw" ];
            ProtectSystem = "strict";
            ReadWritePaths = [ "${cfg.baseDir}/guests/%i" "/run/gradient-guests/%i" ];
            ProtectHome = true;
            PrivateTmp = true;
            ProtectClock = true;
            ProtectControlGroups = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            LockPersonality = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
          };
        };

        gradient-guest-dns = lib.mkIf guestDnsForwarder {
          description = "Forwarder for DNS queries from Gradient guests.";
          wantedBy = [ "multi-user.target" ];
          after = [ "network.target" ];
          serviceConfig = {
            ExecStart = lib.concatStringsSep " " [
              (lib.getExe' pkgs.dnsmasq "dnsmasq")
              "--keep-in-foreground"
              "--conf-file=/dev/null"
              "--pid-file"
              "--no-hosts"
              "--bind-dynamic"
              "--interface=${exec.bridge}"
              "--except-interface=lo"
            ];
            Restart = "on-failure";
            DynamicUser = true;
            AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
            CapabilityBoundingSet = [ "CAP_NET_BIND_SERVICE" ];
            LockPersonality = true;
            MemoryDenyWriteExecute = true;
            NoNewPrivileges = true;
            PrivateDevices = true;
            ProtectClock = true;
            ProtectControlGroups = true;
            ProtectHome = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectProc = "invisible";
            ProtectSystem = "strict";
            RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" "AF_NETLINK" ];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            SystemCallArchitectures = "native";
            SystemCallFilter = [ "@system-service" ];
          };
        };
      };
    };

    services.udev.extraRules = lib.mkIf (hasDevice "vfio") ''
      SUBSYSTEM=="vfio", GROUP="gradient-worker", MODE="0660"
    '';

    boot = {
      kernelModules = lib.mkIf (hasDevice "usb") [ "usbip-host" ];

      kernel.sysctl = lib.mkIf (exec.subnet.v6 != null) {
        "net.ipv6.conf.${exec.bridge}.accept_ra" = 0;
        "net.ipv6.conf.${exec.bridge}.accept_dad" = 0;
      };
    };

    networking = {
      bridges.${exec.bridge}.interfaces = [ ];
      interfaces.${exec.bridge} = {
        macAddress = lib.mkDefault "06:47:52:00:00:01";
        ipv4.addresses = [{
          address = bridgeV4Address;
          inherit (subnetV4) prefixLength;
        }];
        ipv6.addresses = lib.optional (exec.subnet.v6 != null) {
          address = bridgeIpv6Address;
          inherit (subnetV6) prefixLength;
        };
      };
      nat = lib.mkIf exec.allow.network {
        enable = true;
        enableIPv6 = exec.subnet.v6 != null;
        internalInterfaces = [ exec.bridge ];
      };
      firewall.interfaces.${exec.bridge} = {
        allowedUDPPorts = lib.optional guestDnsForwarder 53;
        allowedTCPPorts = lib.optional guestDnsForwarder 53 ++ exec.allow.guestConnectableHostTcpPorts;
      };
    };
  };
}
