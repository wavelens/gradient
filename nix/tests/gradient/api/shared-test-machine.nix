/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib, ... }: let
  # The secret formats are taken from the cache test, where the provisioner is accepting them.
  # The API key file is holding the SHA-256 of the raw token behind the `GRAD${stateApiKeyRaw}` bearer.
  statePwHash = pkgs.writeText "state-pw-hash" "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";
  stateSshKey = pkgs.writeText "state-ssh-key" ''
    -----BEGIN OPENSSH PRIVATE KEY-----
    b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
    QyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOgAAAJALQNCyC0DQ
    sgAAAAtzc2gtZWQyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOg
    AAAEAROowXB/e8+691yZgfHOASTPVyIM2Hx7U9RpmAtUda++V789QMO64j2Hz5WIXIcxCO
    oBFJGEslxgqdrLsyt+U6AAAABm5vbmFtZQECAwQFBgc=
    -----END OPENSSH PRIVATE KEY-----
  '';
  stateSigningKey = pkgs.writeText "state-cache-key" "22yRW7p/hxuPRWJh9pcfGH0oXPk2MFUuG0wIA1rfq1BvDbvMqzMZS+er/BE8ucbxNSG5KZ8B0ELO4TJal8mZlw==";
  stateApiKeyRaw = "statecitokenrawvalue";
  stateApiKeyHash = pkgs.writeText "state-api-key" (builtins.hashString "sha256" stateApiKeyRaw);
in {
  imports = [ ../../../modules/gradient.nix ../../harness/server-secrets.nix ];

  networking.hosts = {
    "127.0.0.1" = [ "gradient.local" ];
    "203.0.113.10" = [ "cache.example.com" "mirror.example.com" ];
  };

  environment = {
    systemPackages = with pkgs; [
      curl
      jq
      gradient-cli
      openssh
    ];

    etc = {
      "gradient/secrets/worker_token".text = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
      "gradient/secrets/git_host_connection".text = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
    };
  };

  services = {
    gradient = {
      enable = true;
      reverseProxy.nginx.enable = true;
      postgres.enable = true;
      domain = "gradient.local";
      useTls = false;
      log.level.default = "debug";
      # The value is below the per-task default.
      # A new task must start at this maximum rather than above it (#561).
      eval.maxKeep = 5;
      ssh.enable = true;

      state = {
        users = {
          stateadmin = {
            email = "stateadmin@gradient.local";
            password_file = toString statePwHash;
            email_verified = true;
            superuser = true;
          };
          statemember = {
            email = "statemember@gradient.local";
            password_file = toString statePwHash;
          };
        };

        projects.stateproject = {
          display_name = "State Project";
          description = "Provisioned by state";
          private_key_file = toString stateSshKey;
          public = true;
          created_by = "stateadmin";
          members = [
            { user = "stateadmin"; role = "Admin"; }
            { user = "statemember"; role = "releaser"; }
          ];
          teams = [ { team = "stateteam"; role = "View"; users = true; workers = true; } ];
        };

        roles.releaser = {
          project = "stateproject";
          permissions = [ "viewProject" "triggerEvaluation" ];
        };

        tasks.statetask = {
          project = "stateproject";
          display_name = "State Task";
          repository = "git@gitea.example.com:Wavelens/Gradient.git";
          wildcard = [ "packages.x86_64-linux.**" ];
          concurrency = "hard_abort";
          keep_evaluations = 5;
          created_by = "stateadmin";
          triggers = [
            { type = "polling"; config = { interval_secs = 300; }; }
            { type = "time"; config = { cron = "0 0 2 * * *"; }; }
            { type = "reporter_pull_request"; config = { branches = [ "main" "flake-update/*" ]; require_approval = false; }; }
          ];
          git_host_connection = "state-events";
          flake_input_overrides.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
        };

        caches.statecache = {
          display_name = "State Cache";
          signing_key_file = toString stateSigningKey;
          projects = [ { name = "stateproject"; sign_outputs = false; } ];
          public = true;
          priority = 20;
          local_priority = 5;
          max_storage_gb = 5;
          pull_through = false;
          created_by = "stateadmin";
          members = [ { user = "statemember"; role = "View"; } ];
          roles = [ { name = "cachereaders"; permissions = [ "viewCache" ]; } ];
          upstream_caches = [{
            type = "external";
            display_name = "cache.nixos.org";
            url = "https://cache.nixos.org";
            public_key = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
          }];
        };

        api_keys.state-ci-key = {
          key_file = toString stateApiKeyHash;
          owned_by = "statemember";
          projects.stateproject = [ "viewProject" ];
        };

        workers = {
          stateworker = {
            worker_id = "a0000000-0000-0000-0000-0000000000aa";
            projects = [ "stateproject" ];
            token_file = "/etc/gradient/secrets/worker_token";
            display_name = "State Worker";
            created_by = "stateadmin";
            enable_secrets = false;
          };

          stateteamworker = {
            worker_id = "a0000000-0000-0000-0000-0000000000bb";
            team = "stateteam";
            token_file = "/etc/gradient/secrets/worker_token";
            display_name = "State Team Worker";
            created_by = "stateadmin";
          };
        };

        teams.stateteam = {
          display_name = "State Team";
          members = [ { user = "stateadmin"; role = "Admin"; } { user = "statemember"; } ];
        };

        git_host_connections = {
          state-events = {
            owner = "project/stateproject";
            git_host_type = "gitea";
            base_url = "https://gitea.example.com";
            secret_file = "/etc/gradient/secrets/git_host_connection";
            created_by = "stateadmin";
          };
          state-status = {
            owner = "team/stateteam";
            git_host_type = "gitea";
            base_url = "https://gitea.example.com";
            access_token_file = "/etc/gradient/secrets/git_host_connection";
            receives_events = false;
            reports_status = true;
            created_by = "stateadmin";
          };
        };
      };
    };

    postgresql = {
      enable = true;
      package = pkgs.postgresql_19;
      enableJIT = true;
      enableTCPIP = true;
      ensureDatabases = [ "gradient" ];
      authentication = ''
        host  all      all     0.0.0.0/0      trust
        host all       all     ::0/0        trust
      '';

      settings = {
        log_connections = true;
        logging_collector = true;
        log_disconnections = true;
        log_destination = lib.mkForce "syslog";
      };
    };
  };
}
