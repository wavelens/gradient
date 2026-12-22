/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.gradient.guest;
  inherit (config.boot.kernelPackages) kernel usbip;
  toplevel = config.system.build.toplevel;

  kernelImage = if pkgs.stdenv.hostPlatform.isx86_64 then "${kernel.dev}/vmlinux" else "${kernel}/Image";
  initrd = "${config.system.build.initialRamdisk}/${config.system.boot.loader.initrdFile}";

  guestJson = pkgs.writeText "guest.json" (builtins.toJSON {
    inherit (cfg) cpus;
    memory_mb = cfg.memoryMb;
    cmdline = lib.concatStringsSep " " ([ "init=${toplevel}/init" ] ++ config.boot.kernelParams);
  });

  script = text: {
    mode = "0755";
    text = ''
      #!${pkgs.runtimeShell}
      ${text}
    '';
  };

  agentCommand = name: command: pkgs.writeShellScriptBin name ''
    exec ${cfg.package}/bin/gradient-guest-agent ${command} "$@"
  '';

  nix = config.nix.package.out;
  storeLabel = "nix-store";
  writableStoreLabel = "writable-store";
  storeVsockPort = 7001;
  lowerStore = lib.escapeURL "local?root=/nix/.ro-store&read-only=true";
  # The initrd mounts the overlay below /sysroot, so /proc/mounts never shows the lowerdir check-mount expects.
  guestStore = "local-overlay://?lower-store=${lowerStore}&upper-layer=/nix/.rw-store/upper&check-mount=false";
  escapeSystemdSpecifiers = lib.replaceStrings [ "%" ] [ "%%" ];

  storeImage = pkgs.runCommand "gradient-guest-store.img" {
    nativeBuildInputs = [ pkgs.erofs-utils pkgs.gnutar nix ];
    closure = pkgs.closureInfo { rootPaths = [ toplevel ]; };
  } ''
    export HOME=$TMPDIR
    nix-store --store "local?root=$TMPDIR/lower" --option build-users-group "" \
      --extra-experimental-features ${lib.escapeShellArg (lib.concatStringsSep " " (
        lib.toList (config.nix.settings.experimental-features or [ ])
        ++ lib.toList (config.nix.settings.extra-experimental-features or [ ])
      ))} \
      --option use-sqlite-wal false --option gc-reserved-space 0 \
      --load-db < $closure/registration
    rm -f $TMPDIR/lower/nix/var/nix/db/{reserved,db.sqlite-journal}
    { echo "$TMPDIR/lower/nix"; cat $closure/store-paths; } > members
    tar --create --absolute-names --verbatim-files-from \
      --transform "flags=rSh;s|^$TMPDIR/lower/||" \
      --transform 'flags=rSh;s|^/nix/store/|nix/store/|' \
      --transform 'flags=rSh;s|~nix~case~hack~[[:digit:]]\+||g' \
      --files-from members \
      | mkfs.erofs --quiet --force-uid=0 --force-gid=0 -L ${storeLabel} \
        -U 00000000-0000-0000-0000-000000000000 -T 0 --hard-dereference --tar=f $out
  '';
in {
  options.gradient.guest = {
    enable = lib.mkEnableOption "the guest system of a Gradient exec worker image, with the guest agent";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.gradient.guest;
      defaultText = lib.literalExpression "pkgs.gradient.guest";
      description = "Package that provides {command}`gradient-guest-agent`.";
    };

    preScript = lib.mkOption {
      type = lib.types.lines;
      default = "";
      example = "nvidia-smi";
      description = ''
        Shell script run as root before each exec job's program, once the job context,
        secrets and mounts are in place. A failing script fails the job.
      '';
    };

    postScript = lib.mkOption {
      type = lib.types.lines;
      default = "";
      description = ''
        Shell script run as root after each exec job's program, also when the program failed.
      '';
    };

    cpus = lib.mkOption {
      type = lib.types.ints.between 1 255;
      default = 2;
      description = ''
        Number of virtual CPUs of the warm guests from {option}`services.gradient.worker.exec.preWarm`.
        Exec jobs take a warm guest only when the job's `cpus` and `memoryMb` equal the size of that guest.
      '';
    };

    memoryMb = lib.mkOption {
      type = lib.types.ints.positive;
      default = 500;
      description = "Memory in MiB of each guest booted from this image.";
    };
  };

  config = lib.mkIf cfg.enable {
    boot = {
      loader.grub.enable = false;
      kernelParams = [ "console=ttyS0" ];
      kernelModules = [ "vhci-hcd" "ext4" ];
      blacklistedKernelModules = [ "vsock_loopback" ];
      initrd.kernelModules = [ "virtio_pci" "virtio_blk" "erofs" "virtiofs" "vsock" "vmw_vsock_virtio_transport" ];
    };

    fileSystems = {
      "/" = {
        device = "none";
        fsType = "tmpfs";
        options = [ "mode=0755" ];
      };

      "/nix/.ro-store" = {
        device = "/dev/disk/by-label/${storeLabel}";
        fsType = "erofs";
        options = [ "ro" ];
        neededForBoot = true;
      };

      "/nix/.rw-store" = {
        device = "/dev/disk/by-label/${writableStoreLabel}";
        fsType = "ext4";
        options = [ "noinit_itable" ];
        neededForBoot = true;
      };

      "/nix/store".overlay = {
        lowerdir = [ "/nix/.ro-store/nix/store" ];
        upperdir = "/nix/.rw-store/upper";
        workdir = "/nix/.rw-store/work";
      };
    };

    networking = {
      hostName = lib.mkDefault "gradient";
      useDHCP = false;
      usePredictableInterfaceNames = false;
      firewall.enable = lib.mkDefault false;
    };
    documentation.enable = false;
    nix.settings.experimental-features = [ "nix-command" "flakes" "local-overlay-store" "read-only-local-store" ];
    system = {
      stateVersion = lib.mkDefault lib.trivial.release;

      build = {
        gradientGuestStore = storeImage;
        gradientGuest = pkgs.runCommand "gradient-guest" { } ''
          mkdir $out
          ln -s ${kernelImage} $out/kernel
          ln -s ${initrd} $out/initrd
          ln -s ${toplevel} $out/toplevel
          ln -s ${storeImage} $out/store.img
          cp ${guestJson} $out/guest.json
        '';
      };
    };

    users = {
      groups = { gradient.gid = 1000; kvm = { }; dialout = { }; video = { }; render = { }; };
      users.gradient = {
        isNormalUser = true;
        uid = 1000;
        group = "gradient";
        home = "/home/gradient";
        description = "User for the Gradient exec job";
      };
    };

    services = {
      getty.autologinUser = lib.mkDefault "gradient";

      udev.extraRules = ''
        SUBSYSTEM=="usb", MODE="0660", GROUP="dialout"
      '';
    };

    systemd = {
      sockets.gradient-guest-store = {
        description = "Guest Store from Gradient";
        wantedBy = [ "sockets.target" ];
        listenStreams = [ "vsock::${toString storeVsockPort}" ];
        socketConfig.Accept = true;
      };
      services = {
        "serial-getty@ttyS0".environment.TERM = "xterm-256color";

        nix-daemon.environment.NIX_REMOTE = escapeSystemdSpecifiers guestStore;

        "gradient-guest-store@" = {
          description = "Guest Store Connection from Gradient";
          environment.NIX_REMOTE = "daemon";
          serviceConfig = {
            ExecStart = "${nix}/bin/nix-daemon --stdio";
            StandardInput = "socket";
            StandardError = "journal";
          };
        };

        gradient-guest-agent = {
          description = "Guest Agent from Gradient";
          wantedBy = [ "multi-user.target" ];
          path = [ pkgs.git pkgs.iproute2 pkgs.util-linux usbip ];
          serviceConfig = {
            ExecStart = lib.getExe' cfg.package "gradient-guest-agent";
            Restart = "always";
          };
        };

        gradient-guest-shutdown = {
          description = "Terminate the Gradient Exec Job on Guest shutdown.";
          after = [ "gradient-guest-agent.service" ];
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = "${pkgs.coreutils}/bin/true";
            ExecStop = "-${lib.getExe' cfg.package "gradient-guest-agent"} shutdown";
            TimeoutStopSec = 5;
          };
        };
      };
    };

    environment = {
      variables.NIX_REMOTE = "daemon";
      etc = {
        "gradient/pre-script" = script cfg.preScript;
        "gradient/post-script" = script cfg.postScript;
      };
      systemPackages = [
        usbip
        pkgs.git
        pkgs.gradient-cli
        (agentCommand "gradient-phase" "phase")
        (agentCommand "gradient-upload" "upload")
      ];
    };

    security.polkit = {
      enable = true;
      extraConfig = ''
        polkit.addRule(function (action, subject) {
          if (subject.user == "gradient" &&
              /^org\.freedesktop\.login1\.(power-off|reboot|halt)(-multiple-sessions|-ignore-inhibit)?$/.test(action.id)) {
            return polkit.Result.YES;
          }
        });
      '';
    };
  };
}
