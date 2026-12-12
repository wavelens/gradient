/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, config, ... }: let
  cfg = config.services.gradient.worker;
in {
  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !(cfg.reverseProxy.nginx.enable && cfg.reverseProxy.caddy.enable);
        message = "services.gradient.worker: a reverse proxy at a time, nginx or caddy, not both";
      }
      {
        assertion = cfg.reverseProxy.nginx.enable || cfg.reverseProxy.caddy.enable -> cfg.domain != "";
        message = "Set `services.gradient.worker.domain` if the reverse proxy is active.";
      }
    ];

    services = {
      nginx = lib.mkIf cfg.reverseProxy.nginx.enable {
        enable = true;
        virtualHosts."${cfg.domain}" = {
          enableACME = lib.mkDefault cfg.useTls;
          forceSSL = lib.mkDefault cfg.useTls;
          locations."/proto" = {
            proxyPass = "http://${cfg.listenAddr}:${toString cfg.port}";
            proxyWebsockets = true;
            recommendedProxySettings = false;
            extraConfig = ''
              proxy_set_header X-Forwarded-For $remote_addr;
              proxy_buffer_size 256k;
              proxy_buffers 4 256k;
              proxy_connect_timeout 90d;
              proxy_send_timeout 90d;
              proxy_read_timeout 90d;
            '';
          };
        };
      };

      caddy = lib.mkIf cfg.reverseProxy.caddy.enable {
        enable = true;
        virtualHosts."${if cfg.useTls then "" else "http://"}${cfg.domain}" = {
          inherit (cfg.reverseProxy.caddy) useACMEHost;
          extraConfig = ''
            handle /proto {
              reverse_proxy http://${cfg.listenAddr}:${toString cfg.port}
            }
            handle {
              respond 404
            }

            ${cfg.reverseProxy.caddy.extraConfig}
          '';
        };
      };
    };
  };
}
