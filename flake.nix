/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  description = "Nix-CI for Teams";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
    nix-grpc-store = {
      url = "github:Mic92/nix-grpc-store";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, flake-utils, crane, ... }@inputs: let
    mkGradient = pkgs: gradientNix: pkgs.callPackage ./nix/packages/gradient.nix {
      craneLib = crane.mkLib pkgs;
      gradient-nix = gradientNix;
    };
    mkGradientLogo = pkgs: pkgs.callPackage ./nix/packages/gradient-logo.nix { };
    mkGradientFrontend = pkgs: pkgs.callPackage ./nix/packages/gradient-frontend.nix {
      gradient-logo = mkGradientLogo pkgs;
    };
    mkGradientCli = pkgs: craneLib: gradientNix: cargoFeatures:
      pkgs.callPackage ./nix/packages/gradient-cli.nix {
        inherit craneLib cargoFeatures;
        gradient-nix = gradientNix;
      };

    pkgsFor = system: import nixpkgs {
      inherit system;
      overlays = map (v: self.overlays.${v}) (builtins.attrNames self.overlays);
      config = { allowUnfree = true; };
    };
  in flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (system: let
    pkgs = pkgsFor system;

    craneLib = crane.mkLib pkgs;

    rustEnv = with pkgs.rustPackages; [
      clippy
    ];

    gradient-report = pkgs.callPackage ./nix/tools/report-inspector { };
    gradient-evalbench-inspector = pkgs.callPackage ./nix/tools/evalbench-inspector { };
  in
  {
    apps = import ./nix/vms { inherit inputs system pkgs; } // {
      standalone = {
        type = "app";
        program = "${(pkgs.nixos [ ./nix/standalone/vm.nix ]).config.system.build.vm}/bin/run-gradient-vm";
      };
      evalbench-multinode-local = {
        type = "app";
        program = pkgs.lib.getExe (import ./nix/tests/bench/evalbench-multinode/evalbench-multinode-local.nix { inherit self pkgs; });
      };
    };
    checks = (import ./nix/tests { inherit self inputs system pkgs; }) // {
      clippy = self.packages.${system}.gradient.clippy;
      unused-dependencies = self.packages.${system}.gradient.unused-dependencies;
      unittest = self.packages.${system}.gradient.tests;
      api-spec = pkgs.runCommand "gradient-api-spec-check" { } ''
        ${self.packages.${system}.gradient.gate}/bin/gradient-api-spec > spec.yaml
        diff -u ${./docs/gradient-api.yaml} spec.yaml
        ${self.packages.${system}.gradient.gate}/bin/gradient-api-spec typescript > api.generated.ts
        diff -u ${./frontend/src/app/core/models/api.generated.ts} api.generated.ts
        touch $out
      '';
      configuration-options-reference-spec = pkgs.runCommand "gradient-configuration-options-check" {
        nativeBuildInputs = [ pkgs.python3 ];
        options = builtins.toJSON (import ./docs/tools/options.nix);
        passAsFile = [ "options" ];
      } ''
        mkdir -p docs/tools backend/gradient-types backend/gradient-worker
        cp ${./docs/tools/options.py} docs/tools/options.py
        cp ${./backend/gradient-types/options.json} backend/gradient-types/options.json
        cp ${./backend/gradient-worker/options.json} backend/gradient-worker/options.json
        python3 docs/tools/options.py < "$optionsPath" > configuration-options.md
        diff -u ${./docs/generated/configuration-options.md} configuration-options.md
        touch $out
      '';
      cli-clippy = self.packages.${system}.gradient-cli-full.clippy;
      cli-unused-dependencies = self.packages.${system}.gradient-cli-full.unused-dependencies;
      cli-unittest = self.packages.${system}.gradient-cli-full.tests;
      cli-static-clippy = self.packages.${system}.gradient-cli-static.clippy;
      frontend-unittest = self.packages.${system}.gradient-frontend.tests;
      inherit gradient-report gradient-evalbench-inspector;
      store-spec = import ./nix/tests/store-spec/check.nix { inherit pkgs; inherit (pkgs) lib; };
      whats-new = import ./nix/tests/whats-new/check.nix { inherit pkgs; inherit (pkgs) lib; };
      repeated-keys = import ./nix/tests/repeated-keys/check.nix { inherit pkgs; inherit (pkgs) lib; };
      release-tag-targets = import ./nix/tests/release-tag-targets/check.nix { inherit pkgs; };
      run-wrapping = import ./nix/tests/run-wrapping/check.nix { inherit pkgs; inherit (pkgs) lib; };
      state-option-evaluation = import ./nix/tests/state-option-evaluation/check.nix { inherit pkgs; inherit (pkgs) lib; };
      test-topologies = import ./nix/tests/harness/check.nix { inherit pkgs; inherit (pkgs) lib; };
      evalbench-summarize = import ./nix/tests/bench/evalbench/check.nix { inherit pkgs; };
      evalbench-multinode-report = import ./nix/tests/bench/evalbench-multinode/check.nix { inherit pkgs; };
      scheduler-speed-report-tests = import ./nix/tests/bench/scheduler_speed_check/check.nix { inherit pkgs; };
      reuse = import ./nix/tests/reuse.nix { inherit pkgs; inherit (pkgs) lib; };
    } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
      invalid-exec-subnet = import ./nix/tests/invalid-exec-subnet/check.nix { inherit pkgs; inherit (pkgs) lib; };
      nginx-caddy-config-checks = import ./nix/tests/nginx-caddy-config-checks/check.nix { inherit pkgs; inherit (pkgs) lib; };
    };

    packages = rec {
      inherit (pkgs) gradient-nix;
      inherit gradient-report gradient-evalbench-inspector;
      gradient = mkGradient pkgs pkgs.gradient-nix;
      gradient-logo = mkGradientLogo pkgs;
      gradient-frontend = mkGradientFrontend pkgs;
      gradient-cli = mkGradientCli pkgs craneLib pkgs.gradient-nix [ "nix" ];

      gradient-cli-static = mkGradientCli pkgs.pkgsStatic (crane.mkLib pkgs.pkgsStatic)
        pkgs.pkgsStatic.gradient-nix [ ];

      gradient-cli-mcpb = pkgs.callPackage ./nix/packages/gradient-cli-mcpb.nix { inherit gradient-cli-static; };
      print-registry-entry = pkgs.callPackage ./nix/packages/print-registry-entry.nix { inherit gradient-cli-mcpb; };

      gradient-cli-full = mkGradientCli pkgs craneLib pkgs.gradient-nix [ "nix" "eval" ];

      gradient-evalbench = import ./nix/tests/bench/evalbench { inherit self pkgs; };
      gradient-evalbench-multinode = import ./nix/tests/bench/evalbench-multinode { inherit self pkgs; };

      default = gradient;
    } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
      gradient-worker-only = (mkGradient pkgs pkgs.gradient-nix).override { workerOnly = true; };
      standalone-image = import ./nix/standalone/image.nix { inherit pkgs; };
      host-agent-systemd-units = import ./nix/packages/host-agent-systemd-units.nix { inherit pkgs; };
    };

    devShells.default = with pkgs; mkShell {
      buildInputs = [
        stdenv.cc.cc.lib
        pam
      ];

      packages = [
        cargo
        cargo-deny
        # cargo-llvm-cov
        cargo-nextest
        cargo-shear
        e2fsprogs
        pkg-config
        rustc
        rustfmt
        rustEnv
        rust-analyzer

        llvmPackages.lld
        lldb

        http-server
        nodejs
        pnpm

        gradient-report
        gradient-evalbench-inspector
        openssl
        sqlite
        postgresql_19
        zstd
      ] ++ lib.optional stdenv.hostPlatform.isLinux virtiofsd;

      nativeBuildInputs = [
        gradient-nix.dev
        pkg-config
        protobuf
        glibc.dev
      ];

      LIBCLANG_PATH = "${llvmPackages.libclang.lib}/lib";
      BINDGEN_EXTRA_CLANG_ARGS = "--sysroot=${glibc.dev}";

      LLVM_COV = "${llvmPackages.llvm}/bin/llvm-cov";
      LLVM_PROFDATA = "${llvmPackages.llvm}/bin/llvm-profdata";

      EXTRA_CCFLAGS = "-I/usr/include";
      RUST_BACKTRACE = 1;

      PLAYWRIGHT_BROWSERS_PATH = "${playwright-driver.browsers}";
      PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = true;

      GRADIENT_SERVE_URL = "http://localhost:3000";
      GRADIENT_DATABASE_URL = "postgres://postgres:postgres@localhost:54321/gradient";
      GRADIENT_WORKER_EVAL_MAX_CONCURRENT = 1;
      GRADIENT_WORKER_BUILD_MAX_CONCURRENT = 8;
      GRADIENT_SECRETS_CRYPT_FILE = pkgs.writeText "crypt_secret_file" "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK";
      GRADIENT_SECRETS_JWT_FILE = pkgs.writeText "jwt_secret_file" "8a2eb7ba959570ff8842f148207524c7b8d731d7a1998584105e951599221f9d";
      GRADIENT_SENTRY_ENABLE = "false";
    };
  }) // {
    lib = {
      mkWorkerImage = import ./nix/worker-image.nix { inherit self nixpkgs; };

      tests = {
        topologies.direct = import ./nix/tests/harness/topologies/direct.nix;
        contract = import ./nix/tests/harness/contract.nix;
        scheduler = { system, topology }: import ./nix/tests/gradient/scheduler/mk.nix {
          inherit self topology;
          pkgs = pkgsFor system;
        };
        e2e = { system, topology }: import ./nix/tests/gradient/e2e/mk.nix {
          inherit self topology;
          pkgs = pkgsFor system;
        };
      };
    };

    overlays = {
      gradient = final: prev: {
        gradient = mkGradient final (self.overlays.nix final prev).gradient-nix;
      };
      gradient-frontend = final: prev: {
        gradient-frontend = mkGradientFrontend final;
      };
      gradient-cli = final: prev: let
        gradient-nix = (self.overlays.nix final prev).gradient-nix;
      in {
        gradient-cli = mkGradientCli final (crane.mkLib final) gradient-nix [ "nix" ];
        gradient-cli-full = mkGradientCli final (crane.mkLib final) gradient-nix [ "nix" "eval" ];
      };
      default = final: prev:
        (self.overlays.nix final prev)
        // (self.overlays.gradient final prev)
        // (self.overlays.gradient-frontend final prev)
        // (self.overlays.gradient-cli final prev);

      nix = final: prev: {
        gradient-nix = ((prev.nixVersions.nixComponents_2_36.appendPatches (
          # We would love someone getting this upstream!
          map (patch: ./nix/patches/nix + "/${patch}") (builtins.attrNames (builtins.readDir ./nix/patches/nix))
        )).overrideScope (finalScope: prevScope: { withAWS = false; })).nix-everything;
      };
    };

    nixosModules = rec {
      client = ./nix/modules/gradient-client;
      guest = { config, lib, ... }: {
        imports = [ ./nix/modules/guest.nix ];
        nixpkgs.overlays = lib.mkIf config.gradient.guest.enable [ self.overlays.default ];
      };
      gradient = { config, lib, ... }: {
        imports = [ ./nix/modules/gradient.nix ];
        nixpkgs.overlays = lib.mkIf (config.services.gradient.enable || config.services.gradient.worker.enable) [
          self.overlays.default
        ];
        services.gradient.sourceCommitHash = lib.mkDefault (self.rev or self.dirtyRev or null);
      };

      default = gradient;
    };

    darwinModules = rec {
      gradient = { config, lib, ... }: {
        imports = [ ./nix/modules/gradient-worker/darwin-launchd.nix ];
        nixpkgs.overlays = lib.mkIf config.services.gradient.worker.enable [ self.overlays.default ];
      };

      default = gradient;
    };
  };
}
