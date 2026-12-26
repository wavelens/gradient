/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, pkgs, config, ... }: let
  cfg = config.services.gradient;
  secretFilePathType = import ./secret-file-path-type.nix { inherit lib; };
  serverOptions = import ./options.nix {
    inherit lib;
    specs = builtins.fromJSON (builtins.readFile ../../backend/gradient-types/options.json);
    enabledGroups = [ "oidc" "scim" "email" "github_app" "gitea_app" "ssh" ];
    groupSwitches = {
      s3 = cfg: cfg.storage.backend == "s3";
      nix_store = cfg: cfg.storage.backend == "nix-store";
    };
    withoutEnvironment = [ [ "credentialsDir" ] [ "database" "url" ] [ "state" "file" ] [ "state" "validate" ] [ "state" "delete" ] ];

    examples = {
      frontend.logoUrl = "https://example.com/logo.svg";
      log.traceDir = "/var/lib/gradient/trace";
      sentry.dsn = "https://your-key@your-sentry.example.com/1";
    };

    subGroups = {
      "" = [ "frontend" ];
      database = [ "cache" "visitor" "web" ];
      email = [ "smtp" "from" ];
      eval = [ "cache" ];
      log = [ "level" ];
      metrics = [ "retention" "otlp" ];
      proto = [ "anonymous_cache" ];
    };

    writtenByHand = [
      [ "serveUrl" ]
      [ "credentialsDir" ]
      [ "frontend" "url" ]
      [ "frontend" "redirectBrowserRequestsToFrontendPages" ]
      [ "database" "url" ]
      [ "nar" "chunkBytes" ]
      [ "email" "smtp" "host" ]
      [ "email" "smtp" "username" ]
      [ "email" "from" "address" ]
      [ "oidc" "clientId" ]
      [ "oidc" "discoveryUrl" ]
      [ "githubApp" "id" ]
      [ "giteaApp" "instanceBaseUrl" ]
      [ "giteaApp" "clientId" ]
      [ "log" "level" "default" ]
      [ "log" "level" "web" ]
      [ "log" "level" "cache" ]
      [ "log" "level" "proto" ]
      [ "log" "level" "scheduler" ]
      [ "ssh" "enable" ]
      [ "state" "file" ]
      [ "state" "validate" ]
      [ "state" "delete" ]
    ];
  };

  logLevelType = lib.types.enum [ "trace" "debug" "info" "warn" "error" ];
  environmentValue = value: if lib.isBool value then lib.boolToString value else lib.mapNullable toString value;

  proxyMaxBodyBytes = lib.max cfg.http.maxRequestSize
    (lib.max cfg.nar.maxUploadSize cfg.http.maxSourceUploadSize);

  gradient_path_prefixes = [ "/api/" "/cache/" "/channel/" ] ++ lib.optional cfg.scim.enable "/scim/";

  # Loopback entries for proxies on this host appear in the default `http.trustedProxies` list. Exclude them here. Otherwise, local clients of the proxy can choose their own address freely.
  nonLoopbackTrustedProxies = lib.filter (range: !(lib.hasPrefix "127." range || lib.hasPrefix "::1" range)) cfg.http.trustedProxies;

  caddyHandleBlock = { path, scheme ? "http", maxBodyBytes ? null }: ''
    handle ${path} {
      ${lib.optionalString (maxBodyBytes != null) "request_body {\n    max_size ${toString maxBodyBytes}\n  }"}
      reverse_proxy ${scheme}://${cfg.listenAddr}:${toString cfg.port}${lib.optionalString (nonLoopbackTrustedProxies != [ ])
        " {\n    trusted_proxies ${toString nonLoopbackTrustedProxies}\n  }"}
    }
  '';

  nginxWorkerConnections = 16384;

  # Rate limiting and the audit log use X-Forwarded-For from this proxy. Replace the value from the client in nginx. Don't append to it.
  serverLocation = extraConfig: {
    proxyPass = "http://gradient_server";
    recommendedProxySettings = false;
    extraConfig = ''
      proxy_http_version 1.1;
      proxy_set_header Upgrade $http_upgrade;
      proxy_set_header Connection $gradient_connection_header;
      proxy_set_header X-Forwarded-For $remote_addr;
    '' + extraConfig;
  };

  frontendRoot = "${cfg.packages.frontend}/share/gradient-frontend";

  securityHeaders = {
    X-Content-Type-Options = "nosniff";
    Referrer-Policy = "same-origin";
  } // lib.optionalAttrs cfg.useTls {
    Strict-Transport-Security = "max-age=31536000";
  };

  logoUrlOrigin = lib.match "(https?://[^]/?#;,\"$[:space:]]+).*" (toString cfg.frontend.logoUrl);

  indexContentSecurityPolicy = lib.concatStringsSep "; " [
    "default-src 'self'"
    "style-src 'self' 'unsafe-inline'"
    (toString ([ "img-src 'self' data:" ] ++ lib.optionals (logoUrlOrigin != null) logoUrlOrigin))
    "object-src 'none'"
    "base-uri 'self'"
    "frame-ancestors 'none'"
  ];

  # Requests for scripts and styles from an older release fail with status 404. index.html responses break the page for users that still have an old release open.
  hashedAssetPathPattern = "^/[^/]+\\.(js|css)$";
  hashedAssetCacheControl = "public, max-age=31536000, immutable";

  stateJsonFile = pkgs.writers.writeJSON "gradient-state.json" (builtins.removeAttrs cfg.state [ "validate" "delete" ]);

  validatedStateJsonFile = if cfg.state.validate then
    pkgs.runCommand "gradient-state-validated.json" { __structuredAttrs = true; } ''
      ${lib.getExe cfg.packages.server} --state-file ${stateJsonFile} --state-validate
      cp ${stateJsonFile} $out
    ''
  else
    stateJsonFile;

  userPasswordFiles = lib.concatLists (lib.mapAttrsToList (_: user:
    lib.optional (user.password_file != null)
      "gradient_user_${user.username}_password:${user.password_file}"
  ) cfg.state.users);
  projectPrivateKeyFiles = lib.mapAttrsToList (_: project: "gradient_project_${project.name}_private_key:${project.private_key_file}") cfg.state.projects;
  projectSecretFiles = lib.concatLists (lib.mapAttrsToList (_: project:
    lib.mapAttrsToList (name: file: "gradient_project_${project.name}_secret_${name}:${file}") project.secret_files
  ) cfg.state.projects);
  projectPasswordLoadCredentialEntries = lib.concatLists (lib.mapAttrsToList (_: project:
    lib.imap0 (index: credential:
      "gradient_project_${project.name}_git_https_${toString index}_password:${credential.password_file}"
    ) project.git_https_credentials
  ) cfg.state.projects);
  cacheSigningKeyFiles = lib.mapAttrsToList (_: cache: "gradient_cache_${cache.name}_signing_key:${cache.signing_key_file}") cfg.state.caches;
  apiKeyFiles = lib.mapAttrsToList (attribute: api_key: "gradient_api_${attribute}_key:${api_key.key_file}") cfg.state.api_keys;
  upstreamCacheCredentialFiles = lib.concatLists (lib.mapAttrsToList (_: cache:
    lib.concatLists (lib.imap0 (index: upstream:
      lib.optional (upstream.basic_auth_password_file != null)
        "gradient_cache_upstream_${cache.name}_${toString index}_password:${upstream.basic_auth_password_file}"
      ++ lib.optional (upstream.bearer_token_file != null)
        "gradient_cache_upstream_${cache.name}_${toString index}_bearer_token:${upstream.bearer_token_file}"
    ) cache.upstream_caches)
  ) cfg.state.caches);
  workerTokenFiles = lib.mapAttrsToList (_: worker: "gradient_worker_${worker.worker_id}_token:${worker.token_file}") (cfg.state.workers // lib.optionalAttrs (cfg.state.local_worker != null) { ${cfg.state.local_worker.worker_id} = cfg.state.local_worker; });
  gitHostConnectionLoadCredentialEntries = lib.concatLists (lib.mapAttrsToList (label: connection:
    lib.optional (connection.secret_file != null)
      "gradient_git_host_connection_${label}_secret:${connection.secret_file}"
    ++ lib.optional (connection.access_token_file != null)
      "gradient_git_host_connection_${label}_token:${connection.access_token_file}"
  ) cfg.state.git_host_connections);
  localWorker = cfg.worker.enable && cfg.localWorker;
  gradientSynchronousCommit = let
    value = config.services.postgresql.settings.synchronous_commit or "off";
  in if lib.isBool value then (if value then "on" else "off") else value;

  identityHash = builtins.hashString "sha256" "gradient-local-worker:${config.networking.hostName}";
  localIdentity = lib.concatStringsSep "-" [
    (builtins.substring 0 8 identityHash)
    (builtins.substring 8 4 identityHash)
    (builtins.substring 12 4 identityHash)
    (builtins.substring 16 4 identityHash)
    (builtins.substring 20 12 identityHash)
  ];

  localTokenFile = "${cfg.worker.baseDir}/local-token";
  localPeersFile = "${cfg.worker.baseDir}/local-peers";

  actionSecretFields = {
    send_web_request = "token";
    send_matrix_message = "access_token";
    send_slack_message = "webhook_url";
  };

  actionSecretFiles = lib.concatLists (lib.mapAttrsToList (_: task:
    lib.concatMap (action:
      let
        field = actionSecretFields.${action.type} or null;
        file = if field == null then null else action.config."${field}_file" or null;
      in
      lib.optional (file != null) "gradient_action_${task.project}_${task.name}_${action.name}_${field}:${file}"
    ) task.actions
  ) cfg.state.tasks);

  taskPostRequestTriggerSecretFileLoadCredentialEntries = lib.concatLists (lib.mapAttrsToList (_: task:
    lib.concatLists (lib.imap0 (index: trigger:
      lib.optional (trigger.secret_file != null)
        "gradient_trigger_${task.project}_${task.name}_${toString index}_secret:${trigger.secret_file}"
    ) (lib.optionals (task.triggers != null) task.triggers))
  ) cfg.state.tasks);
in {
  disabledModules = [ "services/continuous-integration/gradient/default.nix" ];

  imports = [
    ./gradient-state.nix
    ./gradient-worker
    ./renamed-options.nix
    { options.services.gradient = serverOptions.options; }
  ];

  options = {
    services.gradient = {
      enable = lib.mkEnableOption "Gradient, a Nix-CI for Teams";

      packages = {
        server = lib.mkPackageOption pkgs "gradient" { };
        frontend = lib.mkPackageOption pkgs "gradient-frontend" { };
      };

      environmentVariables = lib.mkOption {
        type = with lib.types; lazyAttrsOf (nullOr (oneOf [ bool int str path ]));
        default = { };
        example = { GRADIENT_GC_INTERVAL_SECS = 600; };
        description = ''
          Environment variables of the Gradient server.
          The [configuration reference](https://gradient.ci/docs/reference/configuration) lists every variable and its default.
          Set a variable to `null` to unset it.
          Secrets belong into {option}`services.gradient.secrets`.
        '';
      };

      domain = lib.mkOption {
        type = lib.types.str;
        example = "gradient.example.com";
        description = "Domain under which Gradient is reachable.";
      };

      serveUrl = lib.mkOption {
        type = lib.types.str;
        default = "http${lib.optionalString cfg.useTls "s"}://${cfg.domain}";
        defaultText = lib.literalExpression ''"http''${lib.optionalString config.services.gradient.useTls "s"}://''${config.services.gradient.domain}"'';
        example = "http://localhost:8080";
        description = ''
          Public URL of Gradient. Set this for a URL other than
          {option}`services.gradient.domain`, for example behind a port mapping.
        '';
      };

      localWorker = lib.mkOption {
        type = lib.types.bool;
        default = cfg.worker.enable;
        defaultText = lib.literalExpression "config.services.gradient.worker.enable";
        description = ''
          Whether to automatically register {option}`services.gradient.worker` on this host with an ID based on the hostname, a token from first boot and a peer file. The worker is part of team `server`. Jobs for projects on that worker run on the server host and can reach the Nix store and network of that host. Administrators can allow the worker per project, or {option}`services.gradient.grantLocalWorkerToNewProjects` can give the worker to every new project. Only superusers can create projects by default after that. See {option}`services.gradient.permissions.createProject`.
        '';
      };

      grantLocalWorkerToNewProjects = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Set whether all new projects receive a local worker on this host. A local worker can access the Nix store, the network, and files that belong to user `gradient-worker` on the server host. Default: `false`. Admins use that default to add a local worker to a project by granting team `server` with the workers flag enabled for that project.
        '';
      };

      reverseProxy = {
        nginx = {
          enable = lib.mkEnableOption "an nginx virtual host for Gradient" // {
            default = !cfg.reverseProxy.caddy.enable;
            defaultText = lib.literalExpression "!config.services.gradient.reverseProxy.caddy.enable";
          };
          useACMEHost = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Host of an existing ACME certificate, passed to
              {option}`services.nginx.virtualHosts.<name>.useACMEHost`. Nginx reuses it instead of
              requesting a new certificate. `null` keeps certificate management with Nginx. Exclusive
              with {option}`services.gradient.reverseProxy.nginx.manageTls`. Has no effect with
              {option}`services.gradient.useTls` disabled.
            '';
          };

          manageTls = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Whether to let nginx obtain and present the TLS certificate itself through the virtual
              host's `enableACME` and `forceSSL` settings. Disable it for upstream proxies (Traefik,
              Cloudflare, load balancers) that terminate TLS and forward plain HTTP to nginx. Keep
              {option}`services.gradient.useTls` enabled in that case for `https://` URLs and
              `Secure` session cookies. Has no effect with {option}`services.gradient.useTls`
              disabled.
            '';
          };

          maxConnectionsPerAddress = lib.mkOption {
            type = lib.types.nullOr lib.types.ints.positive;
            default = 2048;
            description = ''
              Maximum number of requests and live connections one client address can have open at the
              same time. nginx answers requests over the limit with 429. All users behind one NAT
              address or one load balancer share this limit. Set it to `null` to turn the limit off.
            '';
          };
        };

        caddy = {
          enable = lib.mkEnableOption "a Caddy virtual host for Gradient";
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

      frontend = {
        enable = lib.mkEnableOption "the Gradient web frontend" // { default = true; };
        url = lib.mkOption {
          type = lib.types.str;
          default = cfg.serveUrl;
          defaultText = lib.literalExpression "config.services.gradient.serveUrl";
          example = "https://gradient.example.com";
          description = "Public URL of the Gradient frontend, used for links in CI status reports.";
        };

        redirectBrowserRequestsToFrontendPages = lib.mkOption {
          type = lib.types.bool;
          default = cfg.frontend.enable || cfg.frontend.url != cfg.serveUrl;
          defaultText = lib.literalExpression "config.services.gradient.frontend.enable || config.services.gradient.frontend.url != config.services.gradient.serveUrl";
          description = ''
            Whether requests for HTML pages at the binary cache URL redirect to the matching page in the web frontend. One example is clicking a link to a store path in the terminal. Redirects happen at the cache root, `nix-cache-info`, `gradient-cache-info`, `<hash>.narinfo` and `ls/<hash>`. Requests for an HTML page carry `text/html` in their `Accept` header. Nix, curl and API clients receive the plain response unchanged. Default off with {option}`services.gradient.frontend.enable` disabled and {option}`services.gradient.frontend.url` that can still point to {option}`services.gradient.serveUrl`, because no frontend pages exist there.
          '';
        };

      };

      secrets = {
        jwtFile = lib.mkOption {
          type = secretFilePathType;
          description = "File containing the secret used to sign JWTs.";
        };

        cryptFile = lib.mkOption {
          type = secretFilePathType;
          description = "File containing the key used to encrypt secrets in the database.";
        };

        oldCryptFile = lib.mkOption {
          type = lib.types.nullOr lib.types.path;
          default = null;
          description = "File containing the previous key of {option}`services.gradient.secrets.cryptFile`. The server encrypts all stored secrets again with the key in `cryptFile` at start. Remove the option after that start.";
        };
      };

      postgres = {
        enable = lib.mkEnableOption "a local PostgreSQL database for Gradient";

        sharedBuffers = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = "512MB";
          example = "4GB";
          description = ''
            `shared_buffers` of the cluster set up by {option}`services.gradient.postgres.enable`.
            Size it to a quarter of the host's RAM. Gradient's working set is the build graph's
            indexes, and the stock 128 MB cannot keep them resident.

            This value is a single fixed allocation, unlike `work_mem` and `maintenance_work_mem`.
            The default is a quarter of the smallest supported host. Raise it on larger hosts. Set
            it to `null` to keep the PostgreSQL default.
          '';
        };

        effectiveCacheSize = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "12GB";
          description = ''
            `effective_cache_size` of the cluster set up by
            {option}`services.gradient.postgres.enable`. Set it to three quarters of the host's RAM.
            It is a planner hint, not an allocation. Set it to `null` to keep the PostgreSQL
            default.
          '';
        };

        workMem = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "32MB";
          description = ''
            `work_mem` of the cluster set up by {option}`services.gradient.postgres.enable`. Every
            sort or hash node in a query can claim this much. The scheduler's graph walks set a
            higher per-statement limit, except walks seeded by a root array, which keep the
            PostgreSQL default. Use `"32MB"` on a host sized for the three server pools; that is
            too much for a small host. `null` keeps the PostgreSQL default.
          '';
        };

        maintenanceWorkMem = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "1GB";
          description = ''
            `maintenance_work_mem` of the cluster set up by
            {option}`services.gradient.postgres.enable`, used for building indexes and by
            autovacuum. Each of `autovacuum_max_workers` can claim this much at once. Set it to
            `null` to keep the PostgreSQL default.
          '';
        };
      };

      database = {
        url = lib.mkOption {
          type = lib.types.str;
          default = "postgresql://gradient@localhost/gradient?host=/run/postgresql";
          description = "Use a connection URL for PostgreSQL without a password. Files in the Nix store are world-readable and contain the connection URL. Use {option}`services.gradient.database.urlFile` for a URL with a password.";
        };

        urlFile = lib.mkOption {
          type = lib.types.nullOr secretFilePathType;
          default = null;
          example = "/etc/gradient/database_url";
          description = ''
            File containing the PostgreSQL connection URL, taking precedence over
            {option}`services.gradient.database.url`.
          '';
        };

      };

      proto = {
        public = lib.mkEnableOption "exposing `/proto` through the reverse proxy for remote workers and federation";
      };

      nar = {
        chunkBytes = lib.mkOption {
          type = lib.types.ints.between 4096 4194304;
          default = 524288;
          description = ''
            Size in bytes of each outbound `NarPush` chunk, from 4 KiB to 4 MiB.
            Smaller chunks can help slow or high-latency links like Tailscale over DERP.
          '';
        };

      };

      metrics = {
        tokenFile = lib.mkOption {
          type = lib.types.nullOr secretFilePathType;
          default = null;
          description = ''
            File containing the bearer token required to scrape `GET /metrics`. Set it to `null` to
            disable the endpoint.
          '';
        };

      };

      log = {
        level = lib.mkOption {
          type = lib.types.submodule {
            options = {
              default = lib.mkOption {
                type = logLevelType;
                default = "info";
                description = "Default log level.";
              };

              cache = lib.mkOption {
                type = lib.types.nullOr logLevelType;
                default = null;
                description = ''
                  Log level of the cache. Set it to `null` to use
                  {option}`services.gradient.log.level.default`.
                '';
              };

              web = lib.mkOption {
                type = lib.types.nullOr logLevelType;
                default = null;
                description = ''
                  Log level of the web API. Set it to `null` to use
                  {option}`services.gradient.log.level.default`.
                '';
              };

              proto = lib.mkOption {
                type = lib.types.nullOr logLevelType;
                default = null;
                description = ''
                  Log level of the protocol layer. Set it to `null` to use
                  {option}`services.gradient.log.level.default`.
                '';
              };

              scheduler = lib.mkOption {
                type = lib.types.nullOr logLevelType;
                default = null;
                description = ''
                  Log level of the scheduler. Set it to `null` to use
                  {option}`services.gradient.log.level.default`.
                '';
              };
            };
          };
          default = { };
          description = "Log levels per component, overridden at runtime by {env}`RUST_LOG`.";
        };

      };

      oidc = {
        clientId = lib.mkOption {
          type = lib.types.str;
          description = "OIDC client ID.";
        };

        clientSecretFile = lib.mkOption {
          type = secretFilePathType;
          description = "File containing the OIDC client secret.";
        };

        discoveryUrl = lib.mkOption {
          type = lib.types.str;
          description = "OIDC discovery URL.";
        };
      };

      scim = {
        tokenFile = lib.mkOption {
          type = secretFilePathType;
          description = "File containing the SCIM bearer token.";
        };
      };

      email = {
        smtp = {
          host = lib.mkOption {
            type = lib.types.str;
            description = "SMTP server host name.";
          };

          username = lib.mkOption {
            type = lib.types.str;
            description = "SMTP user name.";
          };

          passwordFile = lib.mkOption {
            type = secretFilePathType;
            description = "File containing the SMTP password.";
          };
        };

        from = {
          address = lib.mkOption {
            type = lib.types.str;
            description = "Sender email address.";
          };

        };
      };

      github.accessTokenFile = lib.mkOption {
        type = lib.types.nullOr secretFilePathType;
        default = null;
        description = ''
          File with a GitHub access token for read requests from the Gradient server to github.com.
          Those read requests cover repository polling and commit details. Gradient can only use
          this token, when no HTTPS credentials for
          github.com exist in the project. The installation of the GitHub App for tasks must provide
          no token. Workers never receive this token. Use a fine-grained token with read-only access
          to public repositories. Set `null` to send anonymous requests. GitHub can allow only 60
          anonymous requests per hour.
        '';
      };

      githubApp = {
        enable = lib.mkEnableOption "the GitHub App integration for webhooks and CI status reports";

        id = lib.mkOption {
          type = lib.types.ints.positive;
          description = "GitHub App ID, shown on the App's settings page.";
        };

        privateKeyFile = lib.mkOption {
          type = secretFilePathType;
          description = "File containing the GitHub App's RS256 private key in PEM format.";
        };

        webhookSecretFile = lib.mkOption {
          type = secretFilePathType;
          description = ''
            File containing the secret for verifying GitHub App webhook payloads. It must match the
            secret set on the App's webhook settings page.
          '';
        };
      };

      giteaApp = {
        enable = lib.mkEnableOption "an OAuth2 application for Gitea or Forgejo that project members can use for one-click connection to a Git host";

        instanceBaseUrl = lib.mkOption {
          type = lib.types.str;
          example = "https://codeberg.org";
          description = "Base URL of the Gitea or Forgejo instance that has the OAuth2 application registered.";
        };

        clientId = lib.mkOption {
          type = lib.types.str;
          description = "The client ID of the OAuth2 application.";
        };

        clientSecretFile = lib.mkOption {
          type = secretFilePathType;
          description = "File for the client secret of an OAuth2 application. Register the application on the Git host with redirect URI `<serveUrl>/api/v1/git-host-connections/oauth/callback`.";
        };
      };

      ssh = {
        enable = lib.mkEnableOption "Nix daemon via SSH for `ssh-ng://` substituters, `nix copy` and `nixos-rebuild --build-host`, plus gRPC on web port for same `grpc://` store of nix-grpc-store (project API key in `token-file`)";

        hostKeyFile = lib.mkOption {
          type = lib.types.nullOr secretFilePathType;
          default = null;
          description = ''
            File containing the OpenSSH private host key. Set it to `null` to generate an ed25519
            key in {option}`services.gradient.baseDir` on first start. Several server instances on
            one database need the same key file. Otherwise SSH clients see a changed host key when
            they reach another instance.
          '';
        };

        openFirewall = lib.mkEnableOption "the SSH port in the firewall";
      };

      s3 = {
        secretAccessKeyFile = lib.mkOption {
          type = lib.types.nullOr secretFilePathType;
          default = null;
          description = ''
            File containing the AWS secret access key. Set it to `null` to use instance credentials.
          '';
        };

      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = let
      send_mail_tasks = lib.attrNames (lib.filterAttrs (_: task: lib.any (action: action.type == "send_mail") task.actions) cfg.state.tasks);
      oauth2GitHostNames = lib.attrNames (lib.filterAttrs (_: connection: connection.oauth2_sign_in) cfg.state.git_host_connections);
    in [{
      assertion = send_mail_tasks == [ ] || cfg.email.enable;
      message = "services.gradient.state.tasks: Tasks ${lib.concatStringsSep ", " send_mail_tasks} have a `send_mail` action. This action needs `services.gradient.email.enable = true`.";
    } {
      assertion = oauth2GitHostNames == [ ] || cfg.giteaApp.enable;
      message = "services.gradient.state.git_host_connections: Connections ${lib.concatStringsSep ", " oauth2GitHostNames} have `oauth2_sign_in = true`. This sign-in needs `services.gradient.giteaApp.enable = true`.";
    } {
      assertion = cfg.postgres.enable -> lib.versionAtLeast config.services.postgresql.package.version "19";
      message = "Gradient needs PostgreSQL 19 or newer, but services.postgresql.package is version ${config.services.postgresql.package.version}. Convert the data directory with pg_upgrade, then set services.postgresql.package = pkgs.postgresql_19. The Upgrade Notes of Gradient 2.2 list the steps.";
    } {
      assertion = cfg.localWorker -> cfg.worker.enable;
      message = "services.gradient.localWorker provisions credentials for a worker on this host and requires services.gradient.worker.enable.";
    } {
      assertion = builtins.match "([^:/?#]+://[^/?#@]*:[^/?#@]*@.*|.*[?&]password=.*)" cfg.database.url == null;
      message = "Copies of `services.gradient.database.url` in the Nix store expose the password to any user. Move the URL to a file outside the store. Set `services.gradient.database.urlFile` instead.";
    } {
      assertion = cfg.s3.bucket != null -> cfg.storage.backend == "s3";
      message = "services.gradient.s3.bucket has a value, but services.gradient.storage.backend is \"${cfg.storage.backend}\". Set services.gradient.storage.backend = \"s3\" to keep NAR files in S3, or remove services.gradient.s3.bucket.";
    } {
      assertion = cfg.storage.backend == "nix-store" -> (
        let gcrootsDir = toString cfg.nixStore.gcrootsDir; in
        lib.hasPrefix "/nix/var/nix/gcroots/" gcrootsDir
        && lib.removeSuffix "/" gcrootsDir != "/nix/var/nix/gcroots"
        && !lib.elem ".." (lib.splitString "/" gcrootsDir)
      );
      message = "services.gradient.nixStore.gcrootsDir is \"${toString cfg.nixStore.gcrootsDir}\". Put this directory below /nix/var/nix/gcroots/, not at /nix/var/nix/gcroots/ itself and leave out `..` path segments. Otherwise the garbage collector for Nix can ignore roots in that directory and remove cached store paths.";
    } {
      assertion = cfg.storage.backend == "nix-store" -> !cfg.trust.isolateProjects;
      message = "`trust.isolateProjects` cannot work with `storage.backend = \"nix-store\"`, because all projects share the Nix store of the server host. Use the `file` or `s3` backend.";
    } {
      assertion = cfg.proto.federate -> cfg.proto.discoverable;
      message = "proto.federate requires proto.discoverable to be enabled";
    } {
      assertion = !(cfg.reverseProxy.nginx.enable && cfg.reverseProxy.caddy.enable);
      message = "You can only use one reverse proxy at a time";
    } {
      assertion = !(cfg.reverseProxy.nginx.manageTls && cfg.reverseProxy.nginx.useACMEHost != null);
      message = "Nginx managed TLS and externally managed ACME hosts are exclusive";
    }];

    networking.firewall.allowedTCPPorts = lib.mkIf (cfg.ssh.enable && cfg.ssh.openFirewall) [ cfg.ssh.port ];
    nix.settings.trusted-users = lib.mkIf (cfg.storage.backend == "nix-store") [ "gradient" ];
    systemd = {
      tmpfiles = {
        rules = lib.mkIf (cfg.storage.backend == "nix-store") [
          "d ${toString cfg.nixStore.gcrootsDir} 0755 gradient gradient -"
        ];

        settings."10-gradient-trace" = lib.mkIf (cfg.log.traceDir != null) {
          ${cfg.log.traceDir}.d = {
            user = "gradient";
            group = "gradient";
            mode = "0750";
          };
        };
      };

      services = {
        postgresql-setup = lib.mkIf cfg.postgres.enable {
          script = lib.mkAfter ''
            psql -d postgres -v ON_ERROR_STOP=1 -c "ALTER ROLE gradient SET synchronous_commit = '${gradientSynchronousCommit}'"
          '';
        };

        nginx = lib.mkIf cfg.reverseProxy.nginx.enable {
          serviceConfig.LimitNOFILE = lib.mkDefault (2 * nginxWorkerConnections);
        };

        gradient-local-worker-token = lib.mkIf localWorker {
          description = "Gradient local worker credentials";
          requiredBy = [ "gradient-worker.service" ];
          before = [ "gradient-worker.service" ];

          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            User = "gradient-worker";
            Group = "gradient-worker";
            UMask = "0277";
          };

          script = ''
            rm -f ${localTokenFile}.new ${localPeersFile}.new
            if [ ! -s ${localTokenFile} ]; then
              ${lib.getExe pkgs.openssl} rand -base64 48 > ${localTokenFile}.new
              mv ${localTokenFile}.new ${localTokenFile}
            fi
            printf '*:%s\n' "$(cat ${localTokenFile})" > ${localPeersFile}.new
            mv ${localPeersFile}.new ${localPeersFile}
          '';
        };

        gradient-worker = lib.mkIf localWorker {
          after = [ "gradient-local-worker-token.service" ];
        };

        gradient-server = {
          wantedBy = [ "multi-user.target" ];
          after = [
            "network.target"
            "systemd-tmpfiles-setup.service"
          ] ++ lib.optional cfg.postgres.enable "postgresql.target"
            ++ lib.optional localWorker "gradient-local-worker-token.service"
            ++ lib.optional (cfg.storage.backend == "nix-store") "nix-daemon.socket";
          wants = lib.optional (cfg.storage.backend == "nix-store") "nix-daemon.socket";
          requires = lib.optional localWorker "gradient-local-worker-token.service";

          serviceConfig = {
            Type = "notify";
            ExecStart = lib.getExe cfg.packages.server;
            TimeoutStartSec = "infinity";
            StateDirectory = "gradient";
            StateDirectoryMode = "0750";
            UMask = "0027";
            User = "gradient";
            Group = "gradient";
            CapabilityBoundingSet = "";
            LockPersonality = true;
            NoNewPrivileges = true;
            PrivateTmp = true;
            ProtectClock = true;
            ProtectControlGroups = true;
            ProtectHome = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectProc = "invisible";
            ProtectSystem = "strict";
            ReadWritePaths = [ cfg.baseDir ] ++ lib.optional (cfg.log.traceDir != null) cfg.log.traceDir
              ++ lib.optional (cfg.storage.backend == "nix-store") cfg.nixStore.gcrootsDir;
            Restart = "on-failure";
            RestartSec = 10;
            LimitNOFILE = 65535;
            RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_NETLINK" "AF_UNIX" ];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
            SystemCallArchitectures = "native";
            SystemCallFilter = [ "@system-service" "~@privileged" ];
            WorkingDirectory = cfg.baseDir;
            LoadCredential = [
              "gradient_database_url:${if cfg.database.urlFile != null then cfg.database.urlFile else pkgs.writeText "database_url" cfg.database.url}"
              "gradient_crypt_secret:${cfg.secrets.cryptFile}"
              "gradient_jwt_secret:${cfg.secrets.jwtFile}"
              "gradient_state:${validatedStateJsonFile}"
            ] ++ lib.optionals cfg.oidc.enable [
              "gradient_oidc_client_secret:${cfg.oidc.clientSecretFile}"
            ] ++ lib.optionals cfg.scim.enable [
              "gradient_scim_token:${cfg.scim.tokenFile}"
            ] ++ lib.optionals cfg.email.enable [
              "gradient_email_smtp_password:${cfg.email.smtp.passwordFile}"
            ] ++ lib.optionals (cfg.storage.backend == "s3" && cfg.s3.secretAccessKeyFile != null) [
              "gradient_s3_secret_access_key:${cfg.s3.secretAccessKeyFile}"
            ] ++ lib.optionals cfg.githubApp.enable [
              "gradient_github_app_private_key:${cfg.githubApp.privateKeyFile}"
              "gradient_github_app_webhook_secret:${cfg.githubApp.webhookSecretFile}"
            ] ++ lib.optionals cfg.giteaApp.enable [
              "gradient_gitea_app_client_secret:${cfg.giteaApp.clientSecretFile}"
            ] ++ lib.optional (cfg.ssh.enable && cfg.ssh.hostKeyFile != null)
              "gradient_ssh_host_key:${cfg.ssh.hostKeyFile}"
            ++ lib.optional (cfg.secrets.oldCryptFile != null)
              "gradient_old_crypt_secret:${cfg.secrets.oldCryptFile}"
            ++ lib.optional (cfg.metrics.tokenFile != null)
              "gradient_metrics_token:${cfg.metrics.tokenFile}"
            ++ lib.optional (cfg.github.accessTokenFile != null)
              "gradient_github_access_token:${cfg.github.accessTokenFile}"
            ++ userPasswordFiles ++ projectPrivateKeyFiles ++ projectSecretFiles ++ projectPasswordLoadCredentialEntries ++ cacheSigningKeyFiles ++ upstreamCacheCredentialFiles ++ apiKeyFiles
              ++ workerTokenFiles ++ gitHostConnectionLoadCredentialEntries
              ++ actionSecretFiles ++ taskPostRequestTriggerSecretFileLoadCredentialEntries;
          };

          unitConfig = {
            RequiresMountsFor = cfg.baseDir;
            StartLimitIntervalSec = 60;
            StartLimitBurst = 5;
          };

          environment = {
            XDG_CACHE_HOME = "${cfg.baseDir}/www/.cache";
            GRADIENT_SECRETS_CRYPT_FILE = "%d/gradient_crypt_secret";
            GRADIENT_SECRETS_JWT_FILE = "%d/gradient_jwt_secret";
            GRADIENT_STATE_FILE = "%d/gradient_state";
            GRADIENT_STATE_DELETE = lib.boolToString cfg.state.delete;
            GRADIENT_CREDENTIALS_DIR = "%d";
            GRADIENT_DATABASE_URL_FILE = "%d/gradient_database_url";
          } // lib.optionalAttrs cfg.oidc.enable {
            GRADIENT_OIDC_CLIENT_SECRET_FILE = "%d/gradient_oidc_client_secret";
          } // lib.optionalAttrs cfg.scim.enable {
            GRADIENT_SCIM_TOKEN_FILE = "%d/gradient_scim_token";
          } // lib.optionalAttrs cfg.email.enable {
            GRADIENT_EMAIL_SMTP_PASSWORD_FILE = "%d/gradient_email_smtp_password";
          } // lib.optionalAttrs (cfg.storage.backend == "s3" && cfg.s3.secretAccessKeyFile != null) {
            GRADIENT_S3_SECRET_ACCESS_KEY_FILE = "%d/gradient_s3_secret_access_key";
          } // lib.optionalAttrs cfg.githubApp.enable {
            GRADIENT_GITHUB_APP_PRIVATE_KEY_FILE = "%d/gradient_github_app_private_key";
            GRADIENT_GITHUB_APP_WEBHOOK_SECRET_FILE = "%d/gradient_github_app_webhook_secret";
          } // lib.optionalAttrs cfg.giteaApp.enable {
            GRADIENT_GITEA_APP_CLIENT_SECRET_FILE = "%d/gradient_gitea_app_client_secret";
          } // lib.optionalAttrs (cfg.ssh.enable && cfg.ssh.hostKeyFile != null) {
            GRADIENT_SSH_HOST_KEY_FILE = "%d/gradient_ssh_host_key";
          } // lib.optionalAttrs (cfg.secrets.oldCryptFile != null) {
            GRADIENT_SECRETS_OLD_CRYPT_FILE = "%d/gradient_old_crypt_secret";
          } // lib.optionalAttrs (cfg.metrics.tokenFile != null) {
            GRADIENT_METRICS_TOKEN_FILE = "%d/gradient_metrics_token";
          } // lib.optionalAttrs (cfg.github.accessTokenFile != null) {
            GRADIENT_GITHUB_ACCESS_TOKEN_FILE = "%d/gradient_github_access_token";
          } // serverOptions.environment cfg // lib.mapAttrs (_: environmentValue) cfg.environmentVariables;
        };
      };
    };

    services = {
      gradient = lib.mkIf localWorker {
        state = {
          local_worker = {
            display_name = "Local Worker";
            worker_id = localIdentity;
            token_file = localTokenFile;
            team = "server";
            grant_to_new_projects = cfg.grantLocalWorkerToNewProjects;
          };
        };

        permissions.createProject = lib.mkDefault "superusers";

        worker = {
          id = lib.mkDefault localIdentity;
          peersFile = lib.mkDefault localPeersFile;
          serverUrl = lib.mkDefault "ws://127.0.0.1:${toString cfg.port}/proto";
        };
      };

      nginx = lib.mkIf cfg.reverseProxy.nginx.enable {
        enable = true;
        upstreams.gradient_server = {
          servers."${cfg.listenAddr}:${toString cfg.port}" = { };
          extraConfig = "keepalive 64;";
        };
        appendHttpConfig = ''
          map $http_upgrade $gradient_connection_header {
            default upgrade;
            "" "";
          }
        '' + lib.optionalString cfg.frontend.enable ''
          map $uri $gradient_content_security_policy {
            /index.html "${indexContentSecurityPolicy}";
          }
          map $uri $gradient_cache_control {
            /index.html "no-cache";
            "~${hashedAssetPathPattern}" "${hashedAssetCacheControl}";
          }
        '';
        eventsConfig = lib.mkDefault "worker_connections ${toString nginxWorkerConnections};";
        commonHttpConfig = lib.mkIf (cfg.reverseProxy.nginx.maxConnectionsPerAddress != null) ''
          limit_conn_zone $binary_remote_addr zone=gradient_conn_limit:10m;
        '';
        virtualHosts."${cfg.domain}" = {
          inherit (cfg.reverseProxy.nginx) useACMEHost;
          enableACME = lib.mkDefault (cfg.useTls && cfg.reverseProxy.nginx.manageTls);
          forceSSL = lib.mkDefault (cfg.useTls && (cfg.reverseProxy.nginx.manageTls || cfg.reverseProxy.nginx.useACMEHost != null));
          http2 = true;
          http3 = lib.mkDefault cfg.useQuic;
          extraConfig = lib.concatLines (
            lib.optionals (nonLoopbackTrustedProxies != [ ]) (map (range: "set_real_ip_from ${range};") nonLoopbackTrustedProxies ++ [
              "real_ip_header X-Forwarded-For;"
              "real_ip_recursive on;"
            ])
            ++ lib.optionals (cfg.reverseProxy.nginx.maxConnectionsPerAddress != null) [
              "limit_conn gradient_conn_limit ${toString cfg.reverseProxy.nginx.maxConnectionsPerAddress};"
              "limit_conn_status 429;"
            ]
            ++ lib.mapAttrsToList (name: value: "add_header ${name} \"${value}\" always;") securityHeaders
            ++ lib.optionals cfg.frontend.enable [
              "add_header Content-Security-Policy $gradient_content_security_policy;"
              "add_header Cache-Control $gradient_cache_control;"
            ]
          );
          locations = lib.genAttrs gradient_path_prefixes (_: serverLocation ''
            client_max_body_size ${toString proxyMaxBodyBytes};
            # The default buffers of Nginx slow the binary cache. Each uploaded chunk must wait for many round trips with a 16 KB buffer for the request body. Parallel NAR downloads run at a quarter of the speed with a 4 KB buffer for the response.
            client_body_buffer_size 1m;
            proxy_buffer_size 256k;
            proxy_buffers 4 256k;
            proxy_buffering off;
            proxy_request_buffering off;
            proxy_connect_timeout 1h;
            proxy_send_timeout 1h;
            proxy_read_timeout 1h;
          '') // {
            "/" = lib.mkIf cfg.frontend.enable {
              root = frontendRoot;
              tryFiles = "$uri $uri/ /index.html";
            };

            "~ ${hashedAssetPathPattern}" = lib.mkIf cfg.frontend.enable {
              root = frontendRoot;
              tryFiles = "$uri =404";
            };

            "/proto" = lib.mkIf (cfg.proto.discoverable && cfg.proto.public) (serverLocation ''
              proxy_buffer_size 256k;
              proxy_buffers 4 256k;
              proxy_connect_timeout 90d;
              proxy_send_timeout 90d;
              proxy_read_timeout 90d;
            '');

            "~ ^/cache/[^/]+/proto$" = serverLocation ''
              proxy_buffer_size 256k;
              proxy_buffers 4 256k;
              proxy_connect_timeout 1d;
              proxy_send_timeout 1d;
              proxy_read_timeout 1d;
            '';

            "~ ^/nix\\.remote\\.(NixRemote|Scheduler)/" = lib.mkIf cfg.ssh.enable {
              extraConfig = ''
                grpc_pass grpc://${cfg.listenAddr}:${toString cfg.port};
                grpc_set_header X-Forwarded-For $remote_addr;
                grpc_read_timeout 1d;
                grpc_send_timeout 1d;
                client_body_timeout 1d;
                client_max_body_size 0;
              '';
            };
          };
        };
      };

      caddy = lib.mkIf cfg.reverseProxy.caddy.enable {
        enable = true;
        virtualHosts."${if cfg.useTls then "" else "http://"}${cfg.domain}" = {
          inherit (cfg.reverseProxy.caddy) useACMEHost;
          extraConfig = ''
            header {
              ${lib.concatLines (lib.mapAttrsToList (name: value: "?${name} \"${value}\"") securityHeaders)}
            }
            ${lib.concatMapStrings (prefix: caddyHandleBlock { path = "${prefix}*"; maxBodyBytes = proxyMaxBodyBytes; }) gradient_path_prefixes}
            ${lib.optionalString cfg.ssh.enable (caddyHandleBlock { path = "/nix.remote.*"; scheme = "h2c"; })}
            ${lib.optionalString (cfg.proto.discoverable && cfg.proto.public) (caddyHandleBlock { path = "/proto"; })}
            ${
              if cfg.frontend.enable then
                ''
                  handle {
                    root ${frontendRoot}
                    @hashedAsset path_regexp ${hashedAssetPathPattern}
                    handle @hashedAsset {
                      @existingAsset file
                      header @existingAsset Cache-Control "${hashedAssetCacheControl}"
                      file_server
                    }
                    handle {
                      route {
                        try_files {path} /index.html
                        @index path / /index.html
                        header @index {
                          Cache-Control "no-cache"
                          Content-Security-Policy "${indexContentSecurityPolicy}"
                        }
                        file_server
                      }
                    }
                  }
                ''
              else
                ""
            }

            ${cfg.reverseProxy.caddy.extraConfig}
          '';
        };
      };

      postgresql = lib.mkIf cfg.postgres.enable {
        enable = true;
        ensureDatabases = [ "gradient" ];
        settings = {
          max_connections = lib.mkDefault 200;
          random_page_cost = lib.mkDefault 1.1;
          max_locks_per_transaction = lib.mkDefault 2048;
          autovacuum_max_parallel_workers = lib.mkDefault 2;
          wal_compression = lib.mkDefault "zstd";
          wal_buffers = lib.mkDefault "64MB";
          checkpoint_timeout = lib.mkDefault "15min";
        } // lib.optionalAttrs (cfg.postgres.sharedBuffers != null) {
          shared_buffers = cfg.postgres.sharedBuffers;
        } // lib.optionalAttrs (cfg.postgres.effectiveCacheSize != null) {
          effective_cache_size = cfg.postgres.effectiveCacheSize;
        } // lib.optionalAttrs (cfg.postgres.workMem != null) {
          work_mem = cfg.postgres.workMem;
        } // lib.optionalAttrs (cfg.postgres.maintenanceWorkMem != null) {
          maintenance_work_mem = cfg.postgres.maintenanceWorkMem;
        };

        ensureUsers = [{
          name = "gradient";
          ensureDBOwnership = true;
        }];
      };

    };

    users = {
      groups.gradient = { };
      users.gradient = {
        description = "Gradient user";
        isSystemUser = true;
        home = cfg.baseDir;
        createHome = true;
        group = "gradient";
      };
    };
  };
}
