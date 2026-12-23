/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib }:
let
  evaluateWorkerNixos = worker: (import "${pkgs.path}/nixos/lib/eval-config.nix" {
    inherit pkgs;
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      ../../modules/gradient-worker
      {
        services.gradient.worker = {
          enable = true;
          serverUrl = "wss://gradient.example.org/proto";
        } // worker;
        boot.isContainer = true;
        system.stateVersion = lib.trivial.release;
      }
    ];
  }).config;

  workerSystemConfig = evaluateWorkerNixos {
    capabilities.exec = true;
    exec.subnet.v4 = "10.233.0.7/16";
  };
  workerSwapMax = config: config.systemd.services.gradient-worker.serviceConfig.MemorySwapMax or null;
  warnsBlockedGlobalIpv6Networks = allow: lib.any (lib.hasInfix "blockedGlobalIPv6Networks") (evaluateWorkerNixos {
    capabilities.exec = true;
    exec = {
      subnet = { v4 = "10.233.0.0/16"; v6 = "fd00:ec2:6::/64"; };
      inherit allow;
    };
  }).warnings;

  workerSharedModule = import ../../modules/gradient-worker/options-assertions-environment.nix {
    inherit lib pkgs;
    cfg = workerSystemConfig.services.gradient.worker;
  };

  workerUnit = workerSystemConfig.systemd.services.gradient-worker;
  validation = workerSharedModule.checkWorkerEnvironment (builtins.removeAttrs workerUnit.environment [ "PATH" ]);
  failedValidation = pkgs.testers.testBuildFailure validation;
in
assert lib.hasPrefix "${validation}" workerUnit.serviceConfig.ExecStart;
assert workerSwapMax workerSystemConfig == 0;
assert workerSwapMax (evaluateWorkerNixos { }) == null;
assert warnsBlockedGlobalIpv6Networks { network = true; };
assert !warnsBlockedGlobalIpv6Networks { network = false; };
assert !warnsBlockedGlobalIpv6Networks { network = true; blockedGlobalIPv6Networks = [ "2001:db8:1234::/48" ]; };
assert lib.all (assertion: assertion.assertion) workerSystemConfig.assertions;
pkgs.runCommand "invalid-exec-subnet-check" { } ''
  grep -F "Host bits in subnet 10.233.0.7/16 are non-zero. Write the network address 10.233.0.0/16." ${failedValidation}/testBuildFailure.log
  touch $out
''
