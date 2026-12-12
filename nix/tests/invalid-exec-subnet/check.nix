/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib }:
let
  workerSystemConfig = (import "${pkgs.path}/nixos/lib/eval-config.nix" {
    inherit pkgs;
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      ../../modules/gradient-worker
      {
        services.gradient.worker = {
          enable = true;
          serverUrl = "wss://gradient.example.org/proto";
          capabilities.exec = true;
          exec.subnet.v4 = "10.233.0.7/16";
        };
        boot.isContainer = true;
        system.stateVersion = lib.trivial.release;
      }
    ];
  }).config;

  workerSharedModule = import ../../modules/gradient-worker/options-assertions-environment.nix {
    inherit lib pkgs;
    cfg = workerSystemConfig.services.gradient.worker;
  };

  workerUnit = workerSystemConfig.systemd.services.gradient-worker;
  validation = workerSharedModule.validatedWorkerEnvironment (builtins.removeAttrs workerUnit.environment [ "PATH" ]);
  failedValidation = pkgs.testers.testBuildFailure validation;
in
assert lib.hasPrefix "${validation}" workerUnit.serviceConfig.ExecStart;
assert lib.all (assertion: assertion.assertion) workerSystemConfig.assertions;
pkgs.runCommand "invalid-exec-subnet-check" { } ''
  grep -F "Host bits in subnet 10.233.0.7/16 are non-zero. Write the network address 10.233.0.0/16." ${failedValidation}/testBuildFailure.log
  touch $out
''
