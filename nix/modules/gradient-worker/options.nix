/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.services.gradient.worker;
  ipv4CidrRegex = "[0-9]{1,3}(\\.[0-9]{1,3}){3}/[0-9]{1,2}";
  ipv6CidrRegex = "[0-9a-fA-F:]*:[0-9a-fA-F:]*/[0-9]{1,3}";
  sharedWorkerModule = import ./options-assertions-environment.nix { inherit lib pkgs cfg; };
in {
  options.services.gradient.worker = {
    packages = {
      git = lib.mkOption {
        type = lib.types.package;
        default = config.programs.git.package;
        defaultText = lib.literalExpression "config.programs.git.package";
        description = "Git package available to the worker for cloning repositories.";
      };

      ssh = lib.mkOption {
        type = lib.types.package;
        default = config.programs.ssh.package;
        defaultText = lib.literalExpression "config.programs.ssh.package";
        description = ''
          OpenSSH package used as {env}`GIT_SSH_COMMAND` to fetch private flake inputs.
        '';
      };

      guestAgent = lib.mkOption {
        type = lib.types.package;
        default = pkgs.gradient.guest;
        defaultText = lib.literalExpression "pkgs.gradient.guest";
        description = ''
          A package for {command}`gradient-guest-agent`. Set
          {option}`services.gradient.worker.exec.runWithoutVm` and workers start this program on
          the host for each exec job.
        '';
      };

      cloudHypervisor = lib.mkPackageOption pkgs "cloud-hypervisor" { };
      virtiofsd = lib.mkPackageOption pkgs "virtiofsd" { };

      usbip = lib.mkOption {
        type = lib.types.package;
        default = config.boot.kernelPackages.usbip;
        defaultText = lib.literalExpression "config.boot.kernelPackages.usbip";
        description = ''
          USB/IP package with {command}`usbipd` and {command}`usbip`, for
          {option}`services.gradient.worker.exec.devices` entries with `usb`.
        '';
      };
    };

    exec = {
      image = lib.mkOption {
        type = lib.types.package;
        default = (pkgs.nixos {
          imports = [ ../guest.nix ];
          gradient.guest.enable = true;
        }).config.system.build.gradientGuest;
        defaultText = lib.literalExpression "(pkgs.nixos { imports = [ ./guest.nix ]; gradient.guest.enable = true; }).config.system.build.gradientGuest";
        example = lib.literalExpression "gradient.lib.mkWorkerImage { modules = [ ./worker-guest.nix ]; }";
        description = ''
          Guest image for exec jobs, built with `gradient.lib.mkWorkerImage`.
        '';
      };

      useSwap = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Whether to use swap for the worker service and the guests in `gradient-guests.slice`.
          Swapped guests and evaluations run slower. Swap can write secrets in guest memory to
          disk. The kernel can kill guests and evaluations under memory pressure without swap.
        '';
      };

      devices = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule {
          options = {
            name = lib.mkOption {
              type = lib.types.str;
              example = "gpu:h100";
              description = "Device class name that exec jobs ask for.";
            };

            vfio = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              example = [ "0000:17:00.0" "0000:18:00.0" ];
              description = ''
                PCI addresses of the devices in this class, a device per address. The worker
                hot-plugs them into the guest over VFIO. Bind each device to {file}`vfio-pci` first.
              '';
            };

            dev = lib.mkOption {
              type = lib.types.nullOr lib.types.path;
              default = null;
              apply = lib.mapNullable toString;
              example = "/dev/ttyUSB0";
              description = "Host device file for the guest, relayed over vsock.";
            };

            usb = lib.mkOption {
              type = lib.types.nullOr (lib.types.strMatching "[0-9a-f]{4}:[0-9a-f]{4}");
              default = null;
              example = "1d6b:0002";
              description = "USB device as `vendor:product`, attached to the guest over USB/IP.";
            };

            projects = sharedWorkerModule.workerResourceProjectsOption;
          };
        });
        default = [ ];
        example = lib.literalExpression ''
          [
            { name = "gpu:h100"; vfio = [ "0000:17:00.0" "0000:18:00.0" ]; projects = "all"; }
            { name = "kvm"; dev = "/dev/kvm"; projects = "all"; }
            { name = "camera"; usb = "1d6b:0002"; projects = "all"; }
          ]
        '';
        description = ''
          Devices that exec jobs can ask for. Set exactly `vfio`, `dev` or `usb` per entry.
          Devices held by a job stay out of reach for other jobs.
        '';
      };

      mounts = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule {
          options = {
            name = lib.mkOption {
              type = lib.types.str;
              example = "datasets";
              description = "Mount name that exec jobs ask for. Guests find the mount at {file}`/mnt/<name>`.";
            };

            projects = sharedWorkerModule.workerResourceProjectsOption;

            path = lib.mkOption {
              type = lib.types.path;
              apply = toString;
              example = "/srv/datasets";
              description = "A host directory for the guest. A guest can mount this host directory through virtiofs. The host records writes from the guest under the owner and group of this directory. Neither can be root unless readOnly is true.";
            };

            readOnly = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Whether to share the directory read-only.";
            };

            perJob = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = ''
                Whether to give each job a fresh directory below `path`, deleted after the job.
              '';
            };
          };
        });
        default = [ ];
        example = lib.literalExpression ''
          [
            { name = "datasets"; path = "/srv/datasets"; projects = "all"; readOnly = true; }
            { name = "scratch"; path = "/srv/scratch"; projects = "all"; perJob = true; }
          ]
        '';
        description = "Host directories that exec jobs can ask for.";
      };

      allow = {
        ports = lib.mkOption {
          type = lib.types.nullOr (lib.types.listOf (lib.types.oneOf [
            (lib.types.strMatching "[0-9]{1,5}(-[0-9]{1,5})?")
            lib.types.port
            (lib.types.listOf lib.types.port)
          ]));
          default = null;
          example = [ "22" "8000-8100" "6006" ];
          description = ''
            Exec jobs can request guest ports. Each entry is a port like `"22"` or a range like `"8000-8100"`. Older forms `22` and `[ 8000 8100 ]` remain valid. No ports pass with an empty list. `null` is the range 1024 to 65535.
          '';
        };

        allowedPrivateNetworks = lib.mkOption {
          type = lib.types.listOf (lib.types.strMatching "${ipv4CidrRegex}|${ipv6CidrRegex}");
          default = [ ];
          example = [ "10.234.0.0/16" "192.168.10.5/32" "fd00:ec2:7::/64" ];
          description = ''
            Use this option to allow specific private IPv4 and IPv6 networks.
            Guest network filters drop per default private, shared and link-local destinations (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16, etc.) and all IPv6 destinations outside 2000::/3.
            Guests with network access can still reach networks explicitly allowed in this option.
            IPv6 entries only have an effect when exec.subnet.v6 is set.
            Add the guest subnets of other workers for multi-node jobs.
            Add private hosts that the job needs.
            Guests on this worker cannot reach each other, even if those subnets appear in the list.
          '';
        };

        blockedGlobalIPv4Networks = lib.mkOption {
          type = lib.types.listOf (lib.types.strMatching ipv4CidrRegex);
          default = [ ];
          example = [ "198.51.100.0/24" ];
          description = ''
            Public IPv4 networks that guests can't reach (for example, public addresses in the worker's network). Private and reserved ranges stay blocked at all times.
          '';
        };

        blockedGlobalIPv6Networks = lib.mkOption {
          type = lib.types.listOf (lib.types.strMatching ipv6CidrRegex);
          default = [ ];
          example = [ "2001:db8:1234::/48" ];
          description = ''
            IPv6 networks that a guest is forbidden to connect to.
            Set this option together with `exec.subnet.v6`.
            The global IPv6 prefixes of the host's own network (eg: the hosts LAN prefix) should be set here, too.
            The default of `[ ]` blocks nothing.
            This option is ineffective without `exec.subnet.v6`.
          '';
        };

        guestConnectableHostTcpPorts = lib.mkOption {
          type = lib.types.listOf lib.types.port;
          default = [ ];
          example = [ 3000 ];
          description = ''
            TCP ports on the worker host that a guest with network access can reach.
            Guest network filters drop all other connections from a guest to the host.
            A DNS forwarder for guests on the host makes DNS to the bridge address the exception.
            These ports are also open on the host firewall for the guest bridge.
            Set this option when the Gradient server and the jobs share a host and the jobs need to reach its API.
          '';
        };
      };

      sops.keyFile = lib.mkOption {
        type = lib.types.nullOr (import ../secret-file-path-type.nix { inherit lib; });
        default = null;
        example = "/etc/ssh/ssh_host_ed25519_key";
        description = ''
          SSH private key decrypting {option}`services.gradient.worker.exec.sops.files`, an
          Ed25519 or RSA key. The age recipient derives from it.
          The worker reads it through a systemd credential, and
          {command}`systemctl reload gradient-worker` decrypts the files again. `null` decrypts
          no file.
        '';
      };
    };

    reverseProxy = {
      nginx.enable = lib.mkEnableOption "an nginx virtual host for the worker listener";
      caddy = {
        enable = lib.mkEnableOption "a Caddy virtual host for the worker listener";
        useACMEHost = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = ''
            Host of an existing ACME certificate, passed to
            {option}`services.caddy.virtualHosts.<name>.useACMEHost`. Caddy reuses it instead of
            requesting a new certificate. `null` keeps certificate management with Caddy.
          '';
        };

        extraConfig = lib.mkOption {
          type = lib.types.lines;
          default = "";
          description = ''
            Additional lines appended to {option}`services.caddy.virtualHosts.<name>.extraConfig`
            after the reverse proxy setup.
          '';
        };
      };
    };

    allowedPrivateNetworks = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf (lib.types.strMatching "${ipv4CidrRegex}|${ipv6CidrRegex}"));
      default = null;
      example = [ "10.0.0.53/32" "192.168.10.0/24" ];
      description = ''
        Private networks that workers, the Nix daemon and exec jobs without a VM can reach. Filters
        block every private address outside the list. Loopback addresses stay reachable. Include the
        addresses of the Gradient server, the DNS server and the private cache. Set `null` to turn
        the filter off.
      '';
    };

    useTls = lib.mkEnableOption "TLS" // { default = true; };

    domain = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "worker.example.com";
      description = ''
        Domain of the worker's reverse proxy virtual host. Only applies with a reverse proxy
        enabled.
      '';
    };

    build = {
      metrics = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Whether to record per-build peak memory, CPU time, disk I/O and out-of-memory kills.
          This turns on Nix's experimental `cgroups` feature and `use-cgroups` setting and
          delegates cgroup controllers to {file}`nix-daemon.service`. The daemon reports the
          values in each build result. Peak memory, disk I/O and OOM kills need Gradient's
          Nix fork on the daemon. Set this option or enable
          {option}`services.gradient.worker.capabilities.eval` to make the fork the default for
          {option}`nix.package`. Write operations to the store on this fork begin with the Nix
          daemon acquiring the write lock of the Nix database. Concurrent evaluations wait on
          that lock. They don't sleep and retry. The metrics always include wall time.
        '';
      };

      cgroup = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = if cfg.build.metrics then "/sys/fs/cgroup/system.slice/nix-daemon.service" else null;
        defaultText = lib.literalExpression ''
          if config.services.gradient.worker.build.metrics
          then "/sys/fs/cgroup/system.slice/nix-daemon.service"
          else null
        '';
        description = ''
          Cgroup directory of {file}`nix-daemon.service`, the parent of the build cgroups. The
          worker reads each running build's peak memory from it and sends the values with its
          heartbeat. The scheduler reserves the larger of the predicted and the reported peak.
          The build cgroups need {option}`services.gradient.worker.build.metrics` and Gradient's
          Nix fork on the daemon. `null` reports nothing.
        '';
      };

      compileCacheDir = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = if config.nix.settings.sandbox != false then "/var/cache/gradient-worker" else null;
        defaultText = lib.literalExpression ''
          if config.nix.settings.sandbox != false
          then "/var/cache/gradient-worker"
          else null
        '';
        example = "/srv/compiler-files";
        description = ''
          Folder for compiler files stored after a build. Builds for tasks with Enable Compile
          Cache set start from these files. Allow the Nix daemon to mount a copy in the build
          sandbox. Give every user access to the parent folder. The default is `null` when
          {option}`nix.settings.sandbox` is `false`. Set `null` to disable the compile cache on
          this worker.
        '';
      };

      oomScoreAdjust = lib.mkOption {
        type = lib.types.nullOr (lib.types.ints.between (-1000) 1000);
        default = 500;
        description = ''
          Out-of-memory score adjustment for {file}`nix-daemon.service`, inherited by every build
          process. A positive value makes the kernel kill a build process before the worker when
          the host runs out of memory, failing only that build. Evaluation subprocesses use 600
          and die first. `null` leaves the daemon unchanged.
        '';
      };
    };
  };
}
