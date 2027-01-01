/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib }:
let
  hostConfig = reverseProxy: trustedProxies: (import "${pkgs.path}/nixos/lib/eval-config.nix" {
    inherit pkgs;
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      ../../modules/gradient.nix
      {
        services = {
          gradient = {
            enable = true;
            domain = "gradient.example.org";
            useTls = false;
            proto.public = true;
            port = 3000;
            packages = {
              server = pkgs.emptyDirectory;
              frontend = pkgs.writeTextDir "share/gradient-frontend/index.html" "frontend page";
            };
            state.validate = false;
            http = {
              inherit trustedProxies;
              maxRequestSize = 1024;
              maxSourceUploadSize = 1024;
            };
            nar.maxUploadSize = 1024;
            scim = {
              enable = true;
              tokenFile = "/run/secrets/scim";
            };
            secrets = {
              jwtFile = "/run/secrets/jwt";
              cryptFile = "/run/secrets/crypt";
            };
            reverseProxy.${reverseProxy}.enable = true;
          };
          nginx = {
            enableReload = true;
            recommendedProxySettings = true;
            defaultHTTPListenPort = 8080;
            commonHttpConfig = "access_log off;";
          };
          caddy = {
            globalConfig = "http_port 8080";
            virtualHosts."http://gradient.example.org".logFormat = "output discard";
          };
        };
        boot.isContainer = true;
        system.stateVersion = lib.trivial.release;
      }
    ];
  }).config;

  nginxConfig = trustedProxies: (hostConfig "nginx" trustedProxies).environment.etc."nginx/nginx.conf".source;
  caddyConfig = trustedProxies: (hostConfig "caddy" trustedProxies).services.caddy.configFile;
  defaultRanges = [ "127.0.0.1/8" "::1/128" ];
  loadBalancerRanges = defaultRanges ++ [ "192.0.2.0/24" "10.1.0.0/16" ];
in
pkgs.runCommand "nginx-caddy-config-checks" {
  nativeBuildInputs = [ pkgs.python3 pkgs.nginx pkgs.caddy pkgs.util-linux pkgs.iproute2 ];
} ''
  export HOME=$TMPDIR
  unshare --map-root-user --net python3 ${./check.py} \
    nginx ${nginxConfig defaultRanges} ${nginxConfig loadBalancerRanges} \
    caddy ${caddyConfig defaultRanges} ${caddyConfig loadBalancerRanges}
  touch $out
''
