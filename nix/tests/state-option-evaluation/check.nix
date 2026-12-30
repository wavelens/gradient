/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib }:
let
  evaluateGradientStateModuleWithState = state: (lib.evalModules {
    modules = [
      "${pkgs.path}/nixos/modules/misc/assertions.nix"
      ../../modules/gradient-state.nix
      ../../modules/renamed-options.nix
      { services.gradient.state = state; }
    ];
  }).config;

  failedAssertionMessages = state:
    map (a: a.message) (lib.filter (a: !a.assertion) (evaluateGradientStateModuleWithState state).assertions);

  cacheWithUpstreams = upstream_caches: {
    caches.main = {
      created_by = "admin";
      signing_key_file = "/run/keys/cache";
      inherit upstream_caches;
    };
  };

  external = {
    type = "external";
    display_name = "cache.example.org";
    url = "https://cache.example.org";
    public_key = "cache.example.org-1:key";
  };
  internal = {
    type = "internal";
    cache_name = "other";
  };

  first_task_trigger_config_by_trigger = trigger:
    builtins.head (evaluateGradientStateModuleWithState {
      tasks.web = {
        project = "acme";
        repository = "https://example.com/acme/web.git";
        created_by = "admin";
        triggers = [ trigger ];
      };
    }).services.gradient.state.tasks.web.triggers;

  throws = e: !(builtins.tryEval (builtins.deepSeq e e)).success;

  failsWith = state: expected:
    let messages = failedAssertionMessages state;
    in builtins.length messages == 1 && lib.all (part: lib.hasInfix part (builtins.head messages)) expected;

  environmentForConfig = groupSwitches: (import ../../modules/options.nix {
    inherit lib groupSwitches;
    specs = [{
      group = "s3";
      field = "bucket";
      flag = "s3-bucket";
      env = "GRADIENT_S3_BUCKET";
      type = "Option<String>";
      description = "";
      default = null;
      values = [ ];
    }];
  }).environment;

  evaluateGradientSystemConfig = settings: (import "${pkgs.path}/nixos/lib/eval-config.nix" {
      inherit (pkgs.stdenv.hostPlatform) system;
      modules = [
        ../../modules/gradient.nix
        {
          services.gradient = {
            enable = true;
            domain = "gradient.example.org";
            packages.server = pkgs.hello;
          } // settings;
          system.stateVersion = lib.trivial.release;
        }
      ];
    }).config;

  evaluateGradientSystemAssertionMessages = settings:
    map (a: a.message) (lib.filter (a: !a.assertion) (evaluateGradientSystemConfig settings).assertions);

  defaultSystemConfig = evaluateGradientSystemConfig { };
  postgresSystemConfig = evaluateGradientSystemConfig { postgres.enable = true; };

  githubConnectionAutoAddTaskDefaults = settings: (evaluateGradientStateModuleWithState {
    git_host_connections.github-acme = {
      git_host_type = "github";
      owner = "instance";
      created_by = "admin";
      installation_id = 1;
      account_login = "acme";
    } // settings;
  }).services.gradient.state.git_host_connections.github-acme.auto_add_task_defaults;

  taskWithWildcard = wildcard: {
    tasks.web = {
      project = "acme";
      repository = "https://example.com/acme/web.git";
      created_by = "admin";
      inherit wildcard;
    };
  };

  taskWithAction = type: config: {
    tasks.web = {
      project = "acme";
      repository = "https://example.com/acme/web.git";
      created_by = "admin";
      actions = [ { name = "notify"; inherit type config; } ];
    };
  };

  jwtFileOption = jwtFile: (evaluateGradientSystemConfig { secrets = { inherit jwtFile; }; }).services.gradient.secrets.jwtFile;

  projectWithLockFileReaderSettings = settings: {
    projects.acme = {
      created_by = "admin";
      private_key_file = "/run/keys/ssh";
      sbom = {
        lock_file_parsers = [ { name = "deps"; file_pattern = "deps.txt"; inherit settings; } ];
        custom_licenses = [ { license_ref = "LicenseRef-acme"; name = "Acme"; text_file = ./check.nix; } ];
      };
    };
  };

  stateWithManufacturer = manufacturer: {
    projects.acme = {
      created_by = "admin";
      private_key_file = "/run/keys/ssh";
      sbom = { inherit manufacturer; };
    };
  };

  giteaConnection = {
    git_host_type = "gitea";
    owner = "project/acme";
    created_by = "admin";
    base_url = "https://gitea.example.com";
  };
in
assert jwtFileOption "/run/secrets/jwt" == "/run/secrets/jwt";
assert lib.all (file: throws (jwtFileOption file)) [ ./check.nix "${./check.nix}" (pkgs.writeText "jwt" "x") "jwt" ];
assert throws (evaluateGradientStateModuleWithState {
  git_host_connections.gitea-acme = giteaConnection // { access_token_file = ./check.nix; };
}).services.gradient.state.git_host_connections.gitea-acme.access_token_file;
assert lib.all (state: throws (evaluateGradientStateModuleWithState state).services.gradient.state) [
  { users.alice = { email = "alice@example.com"; password_file = ./check.nix; }; }
  { projects.acme = { created_by = "admin"; private_key_file = ./check.nix; }; }
  { projects.acme = { created_by = "admin"; private_key_file = "/run/keys/ssh"; secret_files.token = ./check.nix; }; }
  { caches.main = { created_by = "admin"; signing_key_file = ./check.nix; }; }
  (cacheWithUpstreams [ (external // { bearer_token_file = ./check.nix; }) ])
];
assert !throws (evaluateGradientStateModuleWithState {
  users.alice = { email = "alice@example.com"; password_file = "/run/keys/alice"; };
  projects.acme = { created_by = "admin"; private_key_file = "/run/keys/ssh"; secret_files.token = "/run/keys/token"; };
  inherit (cacheWithUpstreams [ (external // { bearer_token_file = "/run/keys/token"; }) ]) caches;
}).services.gradient.state;
assert !throws (evaluateGradientStateModuleWithState (projectWithLockFileReaderSettings {
  separator.text = ",";
  columns = [ { name_and_version.separator = "@"; } "license" ];
})).services.gradient.state.projects;
assert throws (evaluateGradientStateModuleWithState (projectWithLockFileReaderSettings {
  separator = "comma";
  columns = [ "name" ];
})).services.gradient.state.projects;
assert !throws (evaluateGradientStateModuleWithState (stateWithManufacturer {
  name = "Acme GmbH";
  contact = "sbom@acme.example";
})).services.gradient.state.projects;
assert lib.all (manufacturer: throws (evaluateGradientStateModuleWithState (stateWithManufacturer manufacturer)).services.gradient.state.projects) [
  { signing_cache = "main"; }
  { name = "Acme GmbH"; signing_cache = "main"; }
  { contact = "sbom@acme.example"; signing_cache = "main"; }
];
assert throws (evaluateGradientStateModuleWithState {
  tasks.app = {
    project = "acme";
    created_by = "admin";
    repository = "https://example.com/app";
    products = [ { name = "App"; packages = [ ]; } ];
  };
}).services.gradient.state.tasks;
assert lib.hasInfix "/nix/store/" (lib.findFirst (lib.hasPrefix "gradient_database_url:") ""
  defaultSystemConfig.systemd.services.gradient-server.serviceConfig.LoadCredential);
assert failedAssertionMessages (taskWithAction "send_web_request" { url = "https://example.org"; token_file = "/run/secrets/token"; }) == [ ];
assert failsWith (taskWithAction "send_web_request" { url = "https://example.org"; token = "abc"; })
  [ "tasks.web.actions.notify.config" "`token_file`" ];
assert failsWith (taskWithAction "send_slack_message" { webhook_url = "https://hooks.example.org/x"; }) [ "`webhook_url_file`" ];
assert failsWith (taskWithAction "send_matrix_message" { access_token_file = ./check.nix; }) [ "config.access_token_file" ];
assert lib.any (lib.hasInfix "email.enable") (evaluateGradientSystemAssertionMessages {
  state = taskWithAction "send_mail" { recipients = [ "ops@example.org" ]; };
});
assert lib.any (lib.hasInfix "giteaApp.enable") (evaluateGradientSystemAssertionMessages {
  state.git_host_connections.gitea-acme = giteaConnection // { oauth2_sign_in = true; };
});
assert !lib.any (message: lib.hasInfix "email.enable" message || lib.hasInfix "giteaApp.enable" message)
  (evaluateGradientSystemAssertionMessages { });
assert failedAssertionMessages (taskWithWildcard [ "packages.x86_64-linux.*" ]) == [ ];
assert failsWith (taskWithWildcard "packages.x86_64-linux.*,checks.x86_64-linux.*")
  [ "services.gradient.state.tasks.web.wildcard" "list of patterns" ];
assert failedAssertionMessages (cacheWithUpstreams [ external internal ]) == [ ];
assert failedAssertionMessages { caches.main = { created_by = "admin"; signing_key_file = "/run/keys/cache"; }; } == [ ];
assert failsWith (cacheWithUpstreams [ (external // { display_name = null; }) ])
  [ "caches.main.upstream_caches.0" "`external`" "`display_name`" ];
assert failsWith (cacheWithUpstreams [ external { type = "external"; } ])
  [ "caches.main.upstream_caches.1" "`display_name`, `url`, `public_key`" ];
assert failsWith (cacheWithUpstreams [ { type = "internal"; display_name = "Other"; } ])
  [ "caches.main.upstream_caches.0" "`internal`" "`cache_name`" ];
assert (first_task_trigger_config_by_trigger { type = "reporter_pull_request"; config.branches = [ "main" "flake-update/*" ]; }).config
  == { branches = [ "main" "flake-update/*" ]; };
assert (first_task_trigger_config_by_trigger { type = "reporter_pull_request_comment"; config.word = "nightly"; }).config
  == { word = "nightly"; };
assert (first_task_trigger_config_by_trigger { type = "polling"; }).config == { };
assert throws (first_task_trigger_config_by_trigger { type = "reporter_pull_request"; config.branches = "*"; }).config;
assert throws (first_task_trigger_config_by_trigger { type = "reporter_push"; config.branche = [ "main" ]; }).config;
assert githubConnectionAutoAddTaskDefaults { } == null;
assert (evaluateGradientStateModuleWithState {
  git_host_connections.gitea-acme = {
    git_host_type = "gitea";
    owner = "instance";
    created_by = "admin";
    base_url = "https://gitea.example.com";
  };
}).services.gradient.state.git_host_connections.gitea-acme.auto_add_task_defaults == null;
assert (githubConnectionAutoAddTaskDefaults { auto_add_task_defaults = { }; }).wildcard
  == [ "packages.*.*" "checks.*.*" "devShells.*.*" "nixosConfigurations.*.config.system.build.toplevel" ];
assert map (trigger: trigger.type) (githubConnectionAutoAddTaskDefaults { auto_add_task_defaults = { }; }).triggers
  == [ "reporter_push" "reporter_pull_request" ];
assert (builtins.head (githubConnectionAutoAddTaskDefaults {
  auto_add_task_defaults.triggers = [ { type = "reporter_push"; config.branches = [ "main" ]; } ];
}).triggers).config == { branches = [ "main" ]; };
assert throws (githubConnectionAutoAddTaskDefaults { auto_add_task_defaults.triggers = [ { type = "post_request"; } ]; }).triggers;
assert throws (githubConnectionAutoAddTaskDefaults { auto_add_task_defaults.wildcard = "packages.*.*"; }).wildcard;
assert throws (githubConnectionAutoAddTaskDefaults { auto_add_task_defaults.triggers = [ ]; }).triggers;
assert environmentForConfig { s3 = cfg: cfg.storage.backend == "s3"; } { storage.backend = "s3"; s3.bucket = "b"; }
  == { GRADIENT_S3_BUCKET = "b"; };
assert environmentForConfig { s3 = cfg: cfg.storage.backend == "s3"; } { storage.backend = "file"; s3.bucket = "b"; } == { };
assert environmentForConfig { s3 = [ "s3" "on" ]; } { s3 = { on = true; bucket = "b"; }; } == { GRADIENT_S3_BUCKET = "b"; };
assert environmentForConfig { s3 = [ "s3" "on" ]; } { s3 = { on = false; bucket = "b"; }; } == { };
assert lib.any (a: !a.assertion && lib.hasInfix "storage.backend = \"s3\"" a.message) (lib.evalModules {
  modules = [
    "${pkgs.path}/nixos/modules/misc/assertions.nix"
    ../../modules/gradient-state.nix
    ../../modules/renamed-options.nix
    { services.gradient.s3.enable = true; }
  ];
}).config.assertions;
assert lib.any (lib.hasInfix "transfer limits don't depend on this option") (evaluateGradientSystemAssertionMessages { scheduler.storageBacklogSecs = 300; });
assert !lib.any (lib.hasInfix "storageBacklogSecs") (evaluateGradientSystemAssertionMessages { });
assert lib.any (lib.hasInfix "storage.backend = \"s3\"") (evaluateGradientSystemAssertionMessages { s3.bucket = "b"; });
assert !lib.any (lib.hasInfix "s3.bucket") (evaluateGradientSystemAssertionMessages {
  s3.bucket = "b";
  storage.backend = "s3";
});
assert !lib.any (lib.hasInfix "s3.bucket") (evaluateGradientSystemAssertionMessages { });
assert lib.any (lib.hasInfix "nixStore.gcrootsDir") (evaluateGradientSystemAssertionMessages {
  storage.backend = "nix-store";
  nixStore.gcrootsDir = "/var/lib/gradient/roots";
});
assert lib.all (backend: lib.any (lib.hasInfix "trust.isolateProjects") (evaluateGradientSystemAssertionMessages {
  storage = { inherit backend; };
  trust.isolateProjects = true;
}) == (backend == "nix-store")) [ "file" "s3" "nix-store" ];
assert !(postgresSystemConfig.services.postgresql.settings ? synchronous_commit);
assert lib.hasInfix "ALTER ROLE gradient SET synchronous_commit = 'off'" postgresSystemConfig.systemd.services.postgresql-setup.script;
assert !lib.any (lib.hasInfix "nixStore.gcrootsDir") (evaluateGradientSystemAssertionMessages {
  storage.backend = "nix-store";
});
assert !lib.any (lib.hasInfix "nixStore.gcrootsDir") (evaluateGradientSystemAssertionMessages {
  nixStore.gcrootsDir = "/var/lib/gradient/roots";
});
assert lib.all (gcrootsDir: lib.any (lib.hasInfix "nixStore.gcrootsDir") (evaluateGradientSystemAssertionMessages {
  storage.backend = "nix-store";
  nixStore = { inherit gcrootsDir; };
})) [ "/nix/var/nix/gcroots" "/nix/var/nix/gcroots/" "/nix/var/nix/gcroots/../x" "/nix/var/nix/gcroots/a/../../x" ];
assert !lib.elem "nix-daemon.socket" defaultSystemConfig.systemd.services.gradient-server.after;
assert !(defaultSystemConfig.systemd.services.gradient-server.environment ? NIX_REMOTE);
assert !lib.elem "gradient" defaultSystemConfig.nix.settings.trusted-users;
assert lib.elem "nix-daemon.socket"
  (evaluateGradientSystemConfig { storage.backend = "nix-store"; }).systemd.services.gradient-server.after;
assert lib.hasInfix "limit_conn gradient_conn_limit 2048;"
  defaultSystemConfig.services.nginx.virtualHosts."gradient.example.org".extraConfig;
assert !lib.hasInfix "gradient_conn_limit" (evaluateGradientSystemConfig {
  reverseProxy.nginx.maxConnectionsPerAddress = null;
}).services.nginx.virtualHosts."gradient.example.org".extraConfig;
pkgs.runCommand "state-option-evaluation-check" { } "touch $out"
