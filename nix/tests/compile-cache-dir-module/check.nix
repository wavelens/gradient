/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib }:
let
  evaluateWorkerNixos = settings: (import "${pkgs.path}/nixos/lib/eval-config.nix" {
    inherit pkgs;
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      ../../modules/gradient-worker
      {
        services.gradient.worker = {
          enable = true;
          serverUrl = "wss://gradient.example.org/proto";
        };
        boot.isContainer = true;
        system.stateVersion = lib.trivial.release;
      }
      settings
    ];
  }).config;

  defaultWorker = evaluateWorkerNixos { };
  relaxedSandboxWorker = evaluateWorkerNixos { nix.settings.sandbox = "relaxed"; };
  customFolderWorker = evaluateWorkerNixos {
    services.gradient.worker.build = {
      compileCacheDir = "/srv/compiler-files";
      maxCompilerCacheMb = 2048;
    };
  };
  workersWithoutCache = map evaluateWorkerNixos [
    { nix.settings.sandbox = false; }
    { services.gradient.worker.build.compileCacheDir = null; }
  ];

  cacheDirEnvironment = config:
    config.systemd.services.gradient-worker.environment.GRADIENT_WORKER_BUILD_COMPILE_CACHE_DIR or null;
  tmpfilesRules = config: config.systemd.tmpfiles.settings."10-gradient";
  writablePaths = config: config.systemd.services.gradient-worker.serviceConfig.ReadWritePaths;
  removalUnit = "gradient-worker-remove-leftover-files";

  usesFolder = folder: config:
    cacheDirEnvironment config == folder
    && lib.elem folder (writablePaths config)
    && (tmpfilesRules config).${folder}.d.mode == "0711"
    && (tmpfilesRules config).${folder}.d.user == "gradient-worker"
    && (tmpfilesRules config)."${folder}/leftover".e.age == "mM:0"
    && lib.hasSuffix "--clean --prefix=${folder}/leftover" config.systemd.services.${removalUnit}.serviceConfig.ExecStart
    && !(config.systemd.services.${removalUnit}.serviceConfig ? User)
    && config.systemd.timers.${removalUnit}.timerConfig.OnCalendar == "hourly"
    && lib.elem "timers.target" config.systemd.timers.${removalUnit}.wantedBy;

  usesNoFolder = config:
    cacheDirEnvironment config == null
    && !(config.systemd.services ? ${removalUnit})
    && !(config.systemd.timers ? ${removalUnit})
    && !lib.any (lib.hasPrefix "/var/cache") (lib.attrNames (tmpfilesRules config) ++ writablePaths config);
in
assert usesFolder "/var/cache/gradient-worker" defaultWorker;
assert usesFolder "/var/cache/gradient-worker" relaxedSandboxWorker;
assert usesFolder "/srv/compiler-files" customFolderWorker;
assert customFolderWorker.systemd.services.gradient-worker.environment.GRADIENT_WORKER_BUILD_MAX_COMPILER_CACHE_MB == "2048";
assert lib.all usesNoFolder workersWithoutCache;
pkgs.runCommand "compile-cache-dir-module-check" { } "touch $out"
