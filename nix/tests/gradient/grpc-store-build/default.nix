/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ self, pkgs, ... }: let
  nixWithGrpcStore = (pkgs.callPackage "${self.inputs.nix-grpc-store}/nix/packages" {
    nixPackages = pkgs.nixVersions.nix_2_36.libs;
  }).wrapNix pkgs.nixVersions.nix_2_36;
  tls = pkgs.runCommand "gradient-grpc-store-build-tls" { nativeBuildInputs = [ pkgs.minica ]; } ''
    mkdir $out && cd $out
    minica --domains localhost
  '';
in {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-grpc-store-build";
    globalTimeout = 1800;

    nodes.machine = { lib, ... }: {
      imports = [ ../../../standalone/default.nix ];

      virtualisation = { cores = 4; memorySize = 4096; diskSize = 8192; writableStore = true; };
      nix.settings.substituters = lib.mkForce [ ];

      services = {
        gradient.ssh.enable = true;
        nginx.virtualHosts.localhost = {
          addSSL = true;
          sslCertificate = "${tls}/localhost/cert.pem";
          sslCertificateKey = "${tls}/localhost/key.pem";
        };
      };
    };

    interactive.nodes.machine = import ../../modules/debug-host.nix;

    testScript = ''
      import shlex
      NIX_WITH_GRPC_STORE = "${nixWithGrpcStore}/bin/nix"
      CA_CERTIFICATE = "${tls}/minica.pem"
      DERIVATION_GRAPH = "${./derivation_graph.nix}"
    '' + builtins.readFile ../standalone/checks.py + builtins.readFile ./test.py;
  };
}
