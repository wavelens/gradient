/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, config, ... }: let
  cfg = config.services.gradient-website;
  logDirectory = "/var/log/nginx/gradient-website";

  contentSecurityPolicy = lib.concatStringsSep "; " [
    "default-src 'self'"
    "script-src 'self' 'unsafe-inline'"
    "style-src 'self' 'unsafe-inline'"
    "img-src 'self' data:"
    "font-src 'self'"
    "connect-src 'self'"
    "object-src 'none'"
    "base-uri 'self'"
    "form-action 'self'"
    "frame-ancestors 'none'"
  ];
in {
  options.services.gradient-website = {
    enable = lib.mkEnableOption "gradient.ci website with Gradient documentation";

    package = lib.mkOption {
      type = lib.types.package;
      defaultText = lib.literalExpression "gradient.packages.\${system}.website.override { inherit (config.services.gradient-website) domain; }";
      description = "Static website to serve. The default is the website package of the Gradient flake, built for the configured domain.";
    };

    domain = lib.mkOption {
      type = lib.types.str;
      default = "gradient.ci";
      description = "Domain of the nginx virtual host for the website. Documentation pages link their canonical address to this domain.";
    };

    enableACME = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Request a Let's Encrypt certificate through ACME and redirect HTTP to HTTPS.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.tmpfiles.rules = [
      "d ${logDirectory} 0750 ${config.services.nginx.user} ${config.services.nginx.group} -"
    ];

    services = {
      nginx = {
        enable = true;
        recommendedGzipSettings = lib.mkDefault true;

        virtualHosts.${cfg.domain} = {
          inherit (cfg) enableACME;
          forceSSL = cfg.enableACME;
          root = cfg.package;
          extraConfig = ''
            access_log ${logDirectory}/access.log;
            error_log ${logDirectory}/error.log;
            error_page 404 /docs/404.html;
            add_header Content-Security-Policy "${contentSecurityPolicy}" always;
            add_header X-Content-Type-Options nosniff always;
            add_header Referrer-Policy strict-origin-when-cross-origin always;
          '';
        };
      };

      # Privacy terms on the website promise deletion of server logs after 14 days.
      logrotate = {
        enable = true;
        settings.gradient-website = {
          files = [ "${logDirectory}/access.log" "${logDirectory}/error.log" ];
          frequency = "daily";
          rotate = 13;
          su = "${config.services.nginx.user} ${config.services.nginx.group}";
          compress = true;
          delaycompress = true;
          missingok = true;
          notifempty = true;
          postrotate = "[ ! -f /var/run/nginx/nginx.pid ] || kill -USR1 `cat /var/run/nginx/nginx.pid`";
        };
      };
    };
  };
}
