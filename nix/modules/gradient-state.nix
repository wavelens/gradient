/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, config, ... }: with lib; let
  secretFilePathType = import ./secret-file-path-type.nix { inherit lib; };

  upstreamType = types.submodule {
    options = {
      type = mkOption {
        type = types.enum [ "internal" "external" ];
        description = ''
          Upstream type: `internal` (another Gradient cache) or `external` (a Nix binary cache URL).
        '';
      };

      cache_name = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Name of the internal Gradient cache to use. Required for `internal` upstream caches.
        '';
      };

      display_name = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Display name of the upstream cache. Required for `external` upstream caches. `null`
          uses the name of the internal cache.
        '';
      };

      mode = mkOption {
        type = types.enum [ "ReadWrite" "ReadOnly" "WriteOnly" ];
        default = "ReadWrite";
        description = ''
          Access mode of an internal upstream cache. External upstream caches are always read-only.
        '';
      };

      url = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "URL of the external Nix binary cache. Required for `external` upstream caches.";
      };

      public_key = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Public key of the external Nix binary cache. Required for `external` upstream caches.
        '';
      };

      basic_auth_user = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The username for Basic authentication over HTTP on an external Nix binary cache. Set this option together with `basic_auth_password_file`. Use `https://` for the URL.
        '';
      };

      basic_auth_password_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        example = "/run/secrets/gradient-upstream-password";
        description = ''
          A file with the password for HTTP basic auth on an external Nix binary cache. The server does load it as the systemd credential `''${GRADIENT_CREDENTIALS_DIR}/gradient_cache_upstream_<cache>_<index>_password` and does keep it encrypted. The position of the entry in `upstream_caches` is `<index>`, with a count from 0, internal entries included.
        '';
      };

      bearer_token_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        example = "/run/secrets/gradient-upstream-token";
        description = ''
          A file with a bearer token for an external Nix binary cache. Set this in place of `basic_auth_user` and `basic_auth_password_file`. Servers read it as systemd credential `''${GRADIENT_CREDENTIALS_DIR}/gradient_cache_upstream_<cache>_<index>_bearer_token` and store it encrypted. Use `https://` in the URL.
        '';
      };

      http1_only = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether requests to the external Nix binary cache use HTTP/1.1 only. Enable this
          for caches that break HTTP/2 transfers.
        '';
      };

      never_copy_to_cache = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Use this option to stop Gradient from copying paths from this external Nix binary cache to its own cache. Workers download these paths from the upstream cache when they need them. Workers upload nothing, except the files of a product release for its SBOM. Paths stay available only while the upstream cache keeps them. This option conflicts with `basic_auth_user`, `basic_auth_password_file` and `bearer_token_file`.
        '';
      };

      active = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether the upstream cache is active. Gradient keeps inactive upstream caches but never
          queries them. The UI can toggle this value, and the next server start restores it.
        '';
      };
    };
  };

  userType = types.submodule ({ config, name, ... }: {
    options = {
      username = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Unique user name.";
      };

      name = mkOption {
        type = types.str;
        default = config.username;
        defaultText = "config.username";
        description = "Full name of the user.";
      };

      email = mkOption {
        type = types.str;
        description = "Email address of the user.";
      };

      password_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        description = ''
          A file to store a hashed password. Set `null` to create the account without a local password. That user can sign in only through an identity in `sign_in_identities`.
        '';
      };

      existing_account_id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          UUID of an existing account to take over. Use ``null`` to map a declared user only to an account with the same username in a previous state file. Accounts from another source (registration, SCIM, external sign-in) fall under state management with this option. Servers without this option skip a declared user with a username or email address on one of those accounts and log an error. Takeovers of accounts from another source remove the password, sessions, API keys not declared here, memberships, invitations, external ID links and SCIM external ID. New passwords come from the declared password_file. Previous owners then lose all access. Servers create a user with that UUID when no accounts with that UUID exist. State exports include this value only for users already in the state file.
        '';
      };

      email_verified = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the user's email address is verified.";
      };

      superuser = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the user is a superuser.";
      };

      sign_in_identities = mkOption {
        default = [ ];
        example = [{
          issuer = "https://idp.example.com";
          subject = "248289761001";
        }];
        description = "External sign-in identities that belong to this user. Users in the state file can sign in through OIDC or other login providers only with an identity in this list or an existing link. Gradient never links these users by email address. The server logs show the issuer and subject of refused sign-ins.";
        type = types.listOf (types.submodule {
          options = {
            issuer = mkOption {
              type = types.str;
              description = "Issuer URL of the login provider (`iss` claim for OIDC).";
            };
            subject = mkOption {
              type = types.str;
              description = "Stable ID of the user at the login provider (`sub` claim for OIDC).";
            };
          };
        });
      };
    };
  });

  sbomManufacturerType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "The manufacturer name. An SBOM can't go public without a manufacturer name and contact details, so set this option.";
      };

      contact = mkOption {
        type = types.str;
        description = "Email address or URL for questions about the product. The SBOM can't be published without the manufacturer name and contact, so this option is required.";
      };

      security_contact = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Email address or URL for reports about vulnerabilities in the products.";
      };

      report_encryption_key = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "PGP public key as armored text, for example from `builtins.readFile ./security.asc`. Customers can download this key from the customer page and encrypt reports about vulnerabilities. Never enter a private key.";
      };

      signing_cache = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Name of the cache whose key signs published SBOMs. The project needs a subscription with write access to this cache. The key of a new cache signs only published SBOMs without a signature. Signed SBOMs keep their existing signatures.
        '';
      };
    };
  };

  customLicenseType = types.submodule {
    options = {
      license_ref = mkOption {
        type = types.str;
        example = "LicenseRef-acme-proprietary";
        description = ''
          Add the `LicenseRef-` prefix to the license identifier. Letters, digits, dots and dashes can follow the prefix.
        '';
      };

      name = mkOption {
        type = types.str;
        description = "Name of the license in the UI and in SBOMs.";
      };

      text_file = mkOption {
        type = types.path;
        example = literalExpression "./acme-license.txt";
        description = ''
          A file with UTF-8 license text. Maximum 200,000 characters. The server does one read of this file on each startup. A file in the Nix store is usable, but files in `/home` or `/tmp` are not.
        '';
      };
    };
  };

  textLockSettingsType = types.submodule {
    options = {
      separator = mkOption {
        type = types.either (types.enum [ "whitespace" ]) (types.submodule {
          options.text = mkOption {
            type = types.str;
            description = "Text between two columns.";
          };
        });
        description = ''
          Separator between the columns of a line. Use `whitespace` for spaces and tabs, or `{ text = ","; }` for a specific text.
        '';
      };

      columns = mkOption {
        type = types.listOf (types.either
          (types.enum [ "name" "version" "license" "creator" "source" "checksum" "ignore" ])
          (types.submodule {
            options.name_and_version.separator = mkOption {
              type = types.str;
              description = "Text between the name and the version.";
            };
          }));
        example = [ "name" "version" "license" ];
        description = ''
          Meaning of each column, from left to right. Use `{ name_and_version.separator = "@"; }` for a column with the package name and the version.
        '';
      };

      comment_prefixes = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "#" ];
        description = "Lines that start with one of these texts are comments.";
      };

      dependency_line_prefix = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Lines that start with this text name a dependency of the package above them.";
      };

      ecosystem = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Package ecosystem of the entries, such as `npm` or `pypi`.";
      };

      without_versions = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the file is a list of packages without versions.";
      };
    };
  };

  lockFileReaderType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "Name of the reader in the UI.";
      };

      file_pattern = mkOption {
        type = types.str;
        description = "A file name such as `custom.lock`, or a pattern with `*` like `*.lock`. Slashes aren't allowed.";
      };

      pname = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Use this reader only for files of the package with this name. `null` includes files of all packages.";
      };

      settings = mkOption {
        type = types.nullOr textLockSettingsType;
        default = null;
        description = "Settings for text files with one package per line.";
      };

      wasm_path = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = ''
          A WebAssembly program (max 10 MiB) that reads the lock file. The server reads this file on every startup. Files in the Nix store work. Files in `/home` and `/tmp` don't work.
        '';
      };
    };
  };

  sbomFilePatternType = types.submodule {
    options = {
      file_pattern = mkOption {
        type = types.str;
        description = "A file name, or a pattern with `*` (example: `*.rom`). Slashes don't work.";
      };

      executable = mkOption {
        type = types.bool;
        default = false;
        description = "Whether matching files are executable.";
      };

      archive = mkOption {
        type = types.bool;
        default = false;
        description = "Whether matching files are archives.";
      };
    };
  };

  projectSbomType = types.submodule {
    options = {
      manufacturer = mkOption {
        type = types.nullOr sbomManufacturerType;
        default = null;
        description = ''
          Manufacturer in the SBOMs of the project. A declaration needs `name` and `contact`. With `null`, users can edit the values in the UI. The values of a removed declaration stay in the database and become editable again.
        '';
      };

      custom_licenses = mkOption {
        type = types.listOf customLicenseType;
        default = [ ];
        description = ''
          Licenses that aren't on the list of SPDX licenses. The server deletes a license after its removal from this list. Licenses that SBOM answers use remain and users can edit them in the UI.
        '';
      };

      lock_file_parsers = mkOption {
        type = types.listOf lockFileReaderType;
        default = [ ];
        description = ''
          Readers for formats of lock files unknown to Gradient. A reader uses either `settings` or `wasm_path`. A reader with neither of them reads no packages and its files become questions of the release. The server deletes a reader after its removal from this list.
        '';
      };

      file_patterns = mkOption {
        type = types.listOf sbomFilePatternType;
        default = [ ];
        description = ''
          Patterns for file names. Matching files in a package appear in the SBOM as executables or archives. The server deletes a pattern after its removal from this list.
        '';
      };
    };
  };

  projectType = types.submodule ({ config, name, ... }: {
    options = {
      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Unique project name.";
      };

      display_name = mkOption {
        type = types.str;
        default = config.name;
        defaultText = "config.name";
        description = "Display name of the project.";
      };

      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The UUID of the project. Use `null` to let the server generate a UUID. Set this option to keep a project after a rename. Use the existing UUID of the project to rename a project. Find that UUID in the danger zone of the settings page. Use a new UUID from {command}`uuidgen` for new projects only. A rename with the new UUID can create a new project. The worker's {option}`services.gradient.worker.peersFile` can also refer to the project as `<id>:<token>` in a fully declarative deployment. Values that conflict with an existing project of the same name fail validation on the server.
        '';
      };

      description = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Description of the project. Set to `null` to leave it empty.";
      };

      private_key_file = mkOption {
        type = secretFilePathType;
        description = "File containing the SSH private key used for Git access.";
      };

      secret_files = mkOption {
        type = types.attrsOf secretFilePathType;
        default = { };
        example = { wandb-token = "/run/secrets/wandb-token"; };
        description = ''
          Files with the project secrets of exec jobs, keyed by secret name. The server reads each
          file as a systemd credential and stores its content encrypted.
        '';
      };

      git_https_credentials = mkOption {
        type = types.listOf projectHttpsGitCredentialType;
        default = [ ];
        example = literalExpression ''
          [
            { host = "github.com"; username = "x-access-token"; password_file = "/run/secrets/github-token"; }
          ]
        '';
        description = ''
          Credentials for cloning Git repositories over HTTPS. One credential per host. Evaluations, flake inputs and workers use the credentials for repositories of project tasks and for every host in `git_credential_hosts`. Server processes read each password file as a systemd credential. Those processes store passwords in encrypted form. Later state applications delete every project credential that doesn't appear in this list.
        '';
      };

      git_credential_hosts = mkOption {
        type = types.nullOr (types.listOf types.str);
        default = null;
        example = [ "github.com" "git.example.com:8443" ];
        description = ''
          These are the hosts where Gradient can use project SSH keys and stored HTTPS credentials (for example, `github.com` or `git.example.com:8443`). Gradient can always use the project SSH keys and stored HTTPS credentials for all repositories of project tasks. A repository in a task's flake input override is a repository of that task. Gradient can fetch submodules, flake inputs and build requests from other hosts without credentials. The value `null` is for automatic hosts. Automatic hosts include all hosts in `git_https_credentials` and the SSH hosts of the task repositories of the project. Specified lists replace the automatic hosts. Empty lists allow only the task repositories of the project.
        '';
      };

      public = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the project is visible to all users.";
      };

      hide_build_requests = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether to hide the project's automatic `build-request` task from task listings in the web
          UI. The task still receives evaluations from {command}`gradient build`.
        '';
      };

      allow_exec_in_build_requests = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Build requests from {command}`gradient build` and {command}`gradient run` start the exec jobs that match them. Instance and worker switches still apply. These exec jobs get secrets and SSH keys for the project. Build requests from exec jobs of pull requests from forks without maintainer approval form the exception.
        '';
      };

      enable_nix_channels = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether the project can use Nix channels. Off by default. Projects keep their previous behavior if the setting is off. Channel lists have no effect.
        '';
      };

      nix_channels = mkOption {
        type = types.nullOr (types.attrsOf types.str);
        default = null;
        example = { nixpkgs = "https://channels.nixos.org/nixos-unstable"; };
        description = ''
          Nix channels for the project. Channel names serve as keys. Values are channel URLs, for example a channel on channels.nixos.org or a direct link to a tarball. Names follow the identifier rules of Nix. Those rules reserve `self`. URLs use http or https. Don't include credentials. Use hosts from the server allowlist. Existing channels stay unchanged with `null`. The set (including the empty set) is the only source of truth. Only channels in the set survive the next state apply.
        '';
      };

      task_repositories = mkOption {
        type = types.listOf projectTaskRepoType;
        default = [ ];
        example = literalExpression ''
          [
            { repository = "https://github.com/acme/web"; git_host_connection = "github"; }
          ]
        '';
        description = ''
          Git repositories where task definitions for this project come from `gradient.toml`. Tasks change after a push to the default branch or after a manual sync. Task names start with the repository name. Repositories that were added in the Web UI stay in the project, but they can't update tasks. The first sync can start after the next push or a manual sync.
        '';
      };

      created_by = mkOption {
        type = types.str;
        description = "User name of the project's creator.";
      };

      members = mkOption {
        type = types.nullOr (types.listOf projectMemberType);
        default = null;
        example = literalExpression ''
          [
            { user = "alice"; role = "Admin"; }
            { user = "bob";   role = "Write"; }
            { user = "carol"; role = "releaser"; }
          ]
        '';
        description = ''
          Users with a role in this project. `null` does not modify existing memberships. `created_by` is an Admin.

          A list, also an empty one, is the only source of truth. The next state apply removes every membership that is not in the list and `created_by` does not become Admin automatically. Each member is a user declared in `users`. Declare that user with `email` and without `password_file` to grant a role before first sign-in.
        '';
      };

      teams = mkOption {
        type = types.listOf projectTeamType;
        default = [ ];
        description = ''
          Teams granted on this project. The next state apply removes grants declared here
          before and no longer listed. Grants from the API or from new-project settings stay.
        '';
      };
      owner_team = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "The team with ownership of the project, or `null` when no owner. The team's `new_projects` settings decide the grant for that team on the project.";
      };

      sbom = mkOption {
        type = projectSbomType;
        default = { };
        description = ''
          SBOM settings for a project. Declared entries stay read-only in the UI and API. Users can add their own licenses, lockfile readers and file patterns. The declarative state won't change or delete those user entries.
        '';
      };
    };
  });

  flakeInputOverrideType = types.submodule ({ ... }: {
    options = {
      url = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Flake reference to replace this input. Keep `null` together with `keep_url`.
        '';
      };
      keep_url = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Pull requests that update flake inputs include this input. The URL is the one declared
          in {file}`flake.nix`. Normal evaluations use the revision from {file}`flake.lock`.
          Set either `url` or `keep_url`, not both.
        '';
      };
    };
  });

  productType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = ''
          Name of the product. Unique within the task. The server treats a changed name as a removed product and a new product. With `delete = true`, the server deletes the old product with its releases and their answers. Products with a published SBOM stay with their releases and users can edit them in the UI.
        '';
      };

      packages = mkOption {
        type = types.nonEmptyListOf types.str;
        description = "Attribute paths of the packages in the product, such as `packages.x86_64-linux.app`.";
      };

      tag_patterns = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "v*" ];
        description = "Git tag patterns (e.g. `v*`). Builds of matching tags create releases of the product.";
      };

      next_release_branch = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Git branch for the latest build to appear as the next release. Set `null` to disable this and delete the next release.
        '';
      };

      publish_only_when_complete = mkOption {
        type = types.bool;
        default = false;
        description = "Whether publishing an SBOM requires an answer to every question about it.";
      };

      attach_to_git_host_release = mkOption {
        type = types.bool;
        default = false;
        description = "Make Gradient attach the published SBOM as a file to the release on the Git host.";
      };

      public_page = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the customer page of the product is open to everyone without sign-in.";
      };
    };
  };

  taskType = types.submodule ({ config, name, ... }: {
    options = {
      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          UUID of the task. Set `null` to let the server generate one. Set this value to keep the task, its evaluations and its triggers after a rename. Use the UUID that the task already has to rename the task. Find that UUID in the danger zone of the settings page. Use a new UUID from {command}`uuidgen` for new tasks only. A rename with a new UUID can create a new task. Keep the task in the same project. Values get a rejection from the server when they conflict with an existing task of the same name.
        '';
      };

      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Unique task name.";
      };

      project = mkOption {
        type = types.str;
        description = "Name of the project owning the task.";
      };

      display_name = mkOption {
        type = types.str;
        default = config.name;
        defaultText = "config.name";
        description = "Display name of the task.";
      };

      description = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Description of the task. Set to `null` to leave it empty.";
      };

      repository = mkOption {
        type = types.str;
        description = "Git repository URL of the task.";
      };

      wildcard = mkOption {
        type = types.nonEmptyListOf types.str;
        default = [ "packages.x86_64-linux.**" ];
        description = ''
          Nix attribute paths to evaluate from the flake. A `*` segment takes any attribute name,
          `**` also takes a nested set below it and `x86_64-*` matches part of a name. A pattern
          prefixed with `!` excludes matching paths.
        '';
      };

      active = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the task is active.";
      };

      keep_evaluations = mkOption {
        type = types.ints.positive;
        default = 30;
        description = ''
          Keep this many finished evaluations for metrics and history. Active evaluations don't block garbage collection and don't count toward this number. Garbage collection can remove aborted evaluations first, then the oldest evaluations. The newest evaluation and the newest completed evaluation always stay, even beyond this number. Set the option to a value from 1 to {option}`services.gradient.eval.maxKeep`.
        '';
      };

      wait_for_workers = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether an evaluation waits for a worker when its builds need an architecture or
          system features no connected worker provides. Otherwise the server aborts such an
          evaluation with a warning naming what is missing.
        '';
      };

      retry_failed_builds = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether a new evaluation of this task queues its permanently failed builds and their
          dependents again. Otherwise they stay failed until a user retries the build or the
          evaluation.
        '';
      };

      sign_outputs = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether to sign the build outputs of this task with the cache key. Turn this off for tasks that build untrusted code, such as pull requests from forks. External Nix clients don't trust unsigned paths and those outputs stay private even in a public cache. Paths that another signing task also built still get a signature. Signing also needs a cache subscription of the project with `sign_outputs` on.
        '';
      };

      multi_node_evaluation = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether to let more than one eval worker run an evaluation of this task. The server
          splits an evaluation only when past evaluations of the task predict a gain.
        '';
      };

      exec_enabled = mkOption {
        type = types.bool;
        default = false;
        description = "Whether to run exec jobs of this task. Exec entry points of a task with this option off fail with a message.";
      };

      only_evaluate = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the evaluation of this task can run an evaluation alone. Such evaluations end at evaluation completion, build nothing, and run no exec jobs.";
      };

      restrict_evaluation_fetches = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Evaluate this task with Nix `restrict-eval`. Fetches during evaluation (`builtins.fetchTree`, `fetchurl`, `fetchTarball`, `fetchGit`) can access only the inputs locked in `flake.lock`, the URL prefixes in the server allowlist, and `extra_allowed_uri_prefixes`. Set `false` to let the task fetch any URL during evaluation.
        '';
      };

      extra_allowed_uri_prefixes = mkOption {
        type = types.listOf types.str;
        default = [];
        example = [ "https://example.com/archives" ];
        description = ''
          URL prefixes this task can fetch during evaluation. They add to the URL prefixes that locked flake inputs and the server allow. Prefixes match the same URL or a URL under it at the `/` position. Entries like `github:` allow a whole URL scheme. Nothing changes when `restrict_evaluation_fetches` is `false`.
        '';
      };

      auto_learn_wildcards = mkOption {
        type = types.listOf types.str;
        default = [];
        example = [ "checks.x86_64-linux.vm-*" ];
        description = ''
          Wildcard patterns of the attributes whose skip rules Gradient can learn from past builds. A pull request can skip these attributes after at least 30 successful builds on the target branch with changes to the same files. Failures raise that number up to 240. All attributes always build on the target branch. Learned results can't skip any attribute with an empty list. Only `ignore_path_changes` rules in `skip_path_rules` then allow pull requests to skip attributes.
        '';
      };

      enable_compile_cache = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether Rust builds of this task can start from compiler files of a previous build. Small changes don't trigger a full rebuild. Builds that fail this way rerun without these files. Only Rust builds on Linux workers with a compile cache folder use this option. The output can differ from a build without these files.
        '';
      };

      skip_path_rules = mkOption {
        type = types.listOf (types.submodule {
          options = {
            attributes = mkOption {
              type = types.listOf types.str;
              example = [ "checks.x86_64-linux.vm-*" ];
              description = "Wildcard patterns for the attributes that the rule can apply to. Specify at least one pattern. The pattern `checks.**` can match all checks. A standalone `**` can match only names with one or two parts. Pull requests can skip attributes that match an `ignore_path_changes` rule even without a match from `auto_learn_wildcards`.";
            };

            path = mkOption {
              type = types.str;
              example = "docs";
              description = "File or folder relative to the repository root, without wildcards. The rule also applies to everything under a folder.";
            };

            rule = mkOption {
              type = types.enum [ "ignore_path_changes" "always_build_attribute_on_path_change" "decide_from_learned_results" ];
              description = "`ignore_path_changes`: changes under the path never cause a build in a pull request. `always_build_attribute_on_path_change`: changes under the path always build the attributes. `decide_from_learned_results`: no fixed rule. Use this entry to cancel the rule of a parent folder or an earlier entry for the same path.";
            };
          };
        });
        default = [];
        example = [
          { attributes = [ "checks.**" ]; path = "docs"; rule = "ignore_path_changes"; }
          { attributes = [ "checks.x86_64-linux.vm-*" ]; path = "nixos/modules"; rule = "always_build_attribute_on_path_change"; }
        ];
        description = ''
          Fixed rules for files and folders. Each rule applies to the attributes that match its wildcards. A pull request can skip an attribute when `ignore_path_changes` rules cover all changed files. The rule for the deepest path is in effect and for the same path the last matching entry. These rules take precedence over the rules of learned attributes on the Skip Rules page for the same path. Always Build rules in this list also override Ignore rules of learned attributes for deeper paths.
        '';
      };

      concurrency = mkOption {
        type = types.enum [ "auto" "hard_abort" "soft_abort" "skip" "all" ];
        default = "auto";
        description = ''
          Behavior of a new trigger event while an evaluation of the same branch runs.
          Evaluations of other branches keep running.

          - `auto` starts the new evaluation alongside the running one.
            Once the new evaluation starts building, the older evaluations are cancelled like
            with `hard_abort`, apart from builds the new evaluation also needs.
            A failed evaluation of the new commit leaves the running evaluation alone.
          - `hard_abort` cancels the running evaluation and its builds and starts a new one.
          - `soft_abort` marks the running evaluation aborted and makes the new one canonical.
            Its builds finish, and their outputs flow into the new evaluation.
          - `skip` discards the new event.
          - `all` runs the new evaluation alongside the current one.
        '';
      };

      triggers = mkOption {
        type = types.nullOr (types.listOf triggerType);
        default = null;
        example = literalExpression ''
          [
            {
              type = "polling";
              config = { interval_secs = 60; };
            }
            {
              type = "reporter_push";
              config = { branches = [ "main" "release/*" ]; };
            }
            {
              type = "time";
              config = { cron = "0 0 2 * * *"; };
            }
          ]
        '';
        description = ''
          Evaluation triggers of the task: polling, Git host push, Git host pull request or cron schedule.
          `null` leaves existing triggers untouched, and a new task declared with `null`
          starts with a polling trigger as its default trigger. An empty list is rejected.
        '';
      };

      flake_input_overrides = mkOption {
        type = types.attrsOf flakeInputOverrideType;
        default = {};
        example = literalExpression ''
          {
            nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
            flake-utils.keep_url = true;
          }
        '';
        description = ''
          Overrides applied when fetching flake inputs, one entry per input name. An empty set
          uses {file}`flake.lock` as is.
        '';
      };

      actions = mkOption {
        type = types.listOf actionType;
        default = [];
        example = literalExpression ''
          [
            {
              name = "notify-ops";
              type = "send_mail";
              events = [ "build.failed" ];
              config = {
                recipients = [ "ops@example.com" ];
                subject_template = null;
              };
            }
            {
              name = "notify-hooks";
              type = "send_web_request";
              events = [ "build.completed" "build.failed" ];
              config = {
                url = "https://hooks.example.com/gradient";
                token_file = "/etc/gradient/secrets/notify-hooks-token";
              };
            }
            {
              name = "flake-lock-pr";
              type = "open_pr";
              config = {
                generator = "flake_lock";
                granularity = "per_input";
                verify_gate = "build";
                branch_pattern = "gradient/flake-lock-update/{input}";
                title_template = "flake.lock: update {input}";
                body_template = "Automated flake input update opened by Gradient.";
                update_existing = true;
              };
            }
            {
              name = "evaluate-deploy";
              type = "start_evaluation";
              events = [ "exec_job.completed" ];
              config.task = "deploy";
            }
          ]
        '';
        description = ''
          Task actions include email notifications, web requests, Matrix and Slack messages, pull request automation and evaluation of other tasks. Actions that don't exist at the next state application receive removal. `name` can match those actions.

          Keep the secret files of an action (`token_file`, `access_token_file`, `webhook_url_file`) at the path for systemd credentials, `''${GRADIENT_CREDENTIALS_DIR}/gradient_action_<project>_<task>_<action>_<field>`.
        '';
      };

      git_host_connection = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The name of the connection to the Git host for the task. Webhooks for push and pull requests arrive at this connection. This connection can report commit statuses. Gradient can search for that name in the task project, then in the team owning the project, then in the instance. Triggers `reporter_push` and `reporter_pull_request` need a connection with `receives_events = true`. Connections for a GitHub App also count. `open_pr` actions need a connection with `reports_status = true`. Declare the connection in `git_host_connections`. Use `null` to leave the task without a connection. Gradient doesn't automatically select or link a connection for declared tasks.
        '';
      };

      report_status = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Gradient can report the commit status for each evaluation to the Git host. A `git_host_connection` with `reports_status = true` is necessary.
        '';
      };

      kind = mkOption {
        type = types.enum [ "build_only" "build_and_publish_channel" ];
        default = "build_only";
        description = ''
          What the task does during evaluation. `build_only` does evaluation and build. `build_and_publish_channel` can also publish commits from `channel_branch` as Nix channels. This kind doesn't depend on `enable_nix_channels` of the project.
        '';
      };

      channel_branch = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The branch where tasks of type `build_and_publish_channel` publish evaluated commits as a Nix channel. Required for that type. `null` is the stored value for `build_only` tasks. The value set there has no effect.
        '';
      };

      created_by = mkOption {
        type = types.str;
        description = "User name of the task's creator.";
      };

      products = mkOption {
        type = types.listOf productType;
        default = [ ];
        description = ''
          Products of a task. Products group packages that customers receive together. Releases of a product get one SBOM each. The UI and API treat declared products as read-only. Products that users create in the UI don't change. Products with a published SBOM stay after removal from this list. Users can edit them in the UI.
        '';
      };
    };
  });

  gitHostConnectionType = types.submodule ({ name, ... }: {
    options = {
      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Connection UUID. Set the value to `null` so the server can generate a UUID. Set this value before the first deploy to learn the Webhook URL `/api/v1/hooks/<id>` ahead of time. The URL can stay the same after that, even on a new database or after a rename of the connection. The server can accept only values that have no conflict with an existing connection of the same name. Generate a UUID with {command}`uuidgen`.
        '';
      };

      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Connection name. Unique for each owner.";
      };

      display_name = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Display name for the connection. Set the value to `null` to use `name`.";
      };

      owner = mkOption {
        type = types.str;
        example = "team/acme";
        description = ''
          Connection owner: `instance`, `team/<name>` or `project/<name>`. Tasks use a connection from their project, from the team for that project, or from the instance. Project connections take precedence over team connections with the same name. Team connections take precedence over instance connections with the same name.
        '';
      };

      git_host_type = mkOption {
        type = types.enum [ "gitea" "forgejo" "gitlab" "github" ];
        description = ''
          Git host of the connection. `owner = "instance"` and `installation_id` replace a secret, token and base URL for `github`. Installations of the GitHub App create such a connection automatically. Declared connections with the same installation merge into that connection.
        '';
      };

      receives_events = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether the connection can receive push and pull request webhooks from the Git host at `/api/v1/hooks/<id>`. Set `id` to check this URL before deployment.
        '';
      };

      reports_status = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = ''
          Whether a task with `report_status` can report commit status over the connection. The value `null` means `true` for two cases: `git_host_type = "github"` and `oauth2_sign_in = true`. In all other cases `null` means `false`. Set `base_url` and `access_token_file` (or `oauth2_sign_in`) together with this option on hosts other than GitHub.
        '';
      };

      installation_id = mkOption {
        type = types.nullOr types.int;
        default = null;
        description = ''
          The installation ID of a GitHub App. This value is the number at the end of the installation URL. Set this value for `git_host_type = "github"` connections. Other Git hosts reject this value.
        '';
      };

      account_login = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          The GitHub user or organization that has the App installed. Required for `git_host_type = "github"`. Only repositories of this account fit this connection.
        '';
      };

      auto_add_project = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "acme-corp";
        description = ''
          Project name for a new repository. Gradient can add tasks to this project for each repository with a `flake.nix` file and no tasks in an installation of the GitHub App. This can happen on the first push or pull request of the repository. It can also happen on receipt of the repository by the installation. Create the project in `projects` or the database. Only `git_host_type = "github"` can enable this option. Set `null` to turn this off.
        '';
      };

      auto_add_task_defaults = mkOption {
        type = types.nullOr (types.submodule {
          options = {
            wildcard = mkOption {
              type = types.nonEmptyListOf types.str;
              default = [ "packages.*.*" "checks.*.*" "devShells.*.*" "nixosConfigurations.*.config.system.build.toplevel" ];
              description = "Nix attribute paths that tasks added for new repositories evaluate. The syntax is the same as the task option `wildcard`.";
            };
            report_status = mkOption {
              type = types.bool;
              default = true;
              description = "Whether tasks added for new repositories report commit statuses to GitHub.";
            };
            triggers = mkOption {
              type = types.nonEmptyListOf defaultTriggerType;
              default = [ { type = "reporter_push"; } { type = "reporter_pull_request"; } ];
              description = "Triggers of tasks added for new repositories. The first trigger is the default trigger. The `type` and `config` options are the same as task triggers, except `post_request`, because that trigger type needs a secret.";
            };
          };
        });
        default = null;
        description = ''
          Settings for new tasks in project `auto_add_project`. Gradient can add one such task for each new repository. Server defaults for `null` are wildcard `packages.*.*`, `checks.*.*`, `devShells.*.*`, `nixosConfigurations.*.config.system.build.toplevel` and commit status reporting on. Trigger settings are `reporter_push` and `reporter_pull_request`. Changes apply only to tasks that Gradient can add later. Existing tasks keep their values. Only `git_host_type = "github"` can set these options.
        '';
      };

      secret_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        description = ''
          A file with the HMAC signing secret for webhooks from the Git host. Gradient loads this file as a systemd credential and stores the secret in encrypted form.
        '';
      };

      base_url = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Base URL of the Git host API, such as `https://gitea.example.com`, for commit status reports and pull requests.
        '';
      };

      allowed_repository_hosts = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "ssh.example.com" ];
        description = ''
          Hostnames that URLs of task repositories can use besides the base_url host. An example is ssh.example.com for a Git host that can serve SSH on another host. GitHub connections accept ssh.github.com without this setting. Specify the hostname only. Don't include the scheme, user, port, or path.
        '';
      };

      access_token_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        description = ''
          File for a Git host API token. Commit status reports and pull requests use this token. Gradient can load this file as a systemd credential and save the file in encrypted form. GitHub connections get their credentials from {option}`services.gradient.githubApp` instead.
        '';
      };

      oauth2_sign_in = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether to get the access token from OAuth2 sign-in instead of `access_token_file`. Prerequisites are {option}`services.gradient.giteaApp`, a Gitea or Forgejo `base_url` equal to the `instanceBaseUrl` of {option}`services.gradient.giteaApp` and the owner `project/<name>`. Project members with permission to manage integrations click "Sign in" on the connection under the Git host connections of the project after deploy. Deploys keep the access token from sign-in. Access tokens remain stored in Gradient and refresh automatically. Webhooks from Gradient go into the repositories of all tasks that use this connection. Webhook secrets come from sign-in when `secret_file` is absent. The `reports_status` default is true.
        '';
      };

      created_by = mkOption {
        type = types.str;
        description = "The username of the user who created the connection.";
      };
    };
  });

  triggerConfigType = let
    makeNullableOption = type: description: mkOption {
      type = types.nullOr type;
      default = null;
      inherit description;
    };
    patterns = types.listOf types.str;
  in types.submodule {
    options = {
      interval_secs = makeNullableOption types.ints.positive "Seconds between two checks for the `polling` or `nix_channel_polling` trigger. The minimum value is 10. Use 300 for `polling` and 3600 for `nix_channel_polling` when the value is null.";
      branch = makeNullableOption types.str "The branch that `polling`, `time`, `post_request`, or `nix_channel_polling` triggers evaluate. The remote HEAD is the source for `null`.";
      cron = makeNullableOption types.str "Cron schedule for the `time` trigger in UTC (5 fields (`min hour dom mon dow`) or 6 fields (`sec min hour dom mon dow`)).";
      branches = makeNullableOption patterns "Branch patterns for `reporter_push`, `reporter_pull_request` or `reporter_pull_request_comment` triggers (for example, `[ \"main\" \"release/*\" ]`). An empty list or `null` matches all branches.";
      tags = makeNullableOption patterns "Tag patterns for the reporter_push trigger. An empty list or null can match every tag.";
      releases_only = makeNullableOption types.bool "Restrict the `reporter_push` trigger to releases. Use false for a null value.";
      include_flake_inputs = makeNullableOption types.bool "Whether a push to the repository of a tracked flake input can fire the `reporter_push` trigger. `null` can use `false`.";
      actions = makeNullableOption patterns "Pull request actions that fire the reporter_pull_request trigger. Empty lists match all actions. A null value can select opened, synchronize and reopened.";
      require_approval = makeNullableOption types.bool "Whether pull requests from contributors who don't have write permission wait for approval before `reporter_pull_request` triggers evaluate them. `null` uses `true`.";
      word = makeNullableOption types.str "A word to fire the `reporter_pull_request_comment` trigger from a `/gradient trigger <word>` comment on a pull request. Trigger types of this kind require `word`. The word can contain 1 to 64 ASCII letters, digits, `-`, `_`, or `.`. Case doesn't matter.";
      include_paths = makeNullableOption patterns "Relative path patterns from the repository root. Evaluation can start only for commits that change a file covered by one of these patterns. An empty list or `null` can match every commit.";
      exclude_paths = makeNullableOption patterns "Relative path patterns from the repository root. Changed files that match any of these patterns don't start an evaluation.";
    };
  };

  defaultTriggerType = types.submodule {
    options = {
      type = mkOption {
        type = types.enum [ "polling" "reporter_push" "reporter_pull_request" "reporter_pull_request_comment" "time" "nix_channel_polling" ];
        description = "Trigger kind, as for task triggers.";
      };

      config = mkOption {
        type = triggerConfigType;
        default = { };
        apply = filterAttrs (_: value: value != null);
        description = "Type-specific configuration, as for task triggers.";
      };
    };
  };

  triggerType = types.submodule ({ ... }: {
    options = {
      type = mkOption {
        type = types.enum [ "polling" "reporter_push" "reporter_pull_request" "reporter_pull_request_comment" "time" "post_request" "nix_channel_polling" ];
        description = ''
          Trigger kind, determining the expected `config` and the firing behavior of the trigger.
        '';
      };

      config = mkOption {
        type = triggerConfigType;
        default = { };
        apply = filterAttrs (_: value: value != null);
        example = literalExpression ''
          { interval_secs = 60; }
        '';
        description = ''
          Type-specific configuration. Its shape depends on `type`.

          - `polling` takes `{ interval_secs = 300; branch = "main"; }`. The interval is at
            least 10 seconds, and `branch` defaults to the remote HEAD.
          - `reporter_push` takes
            `{ branches = [ "main" "release/*" ]; tags = [ ]; releases_only = false; include_flake_inputs = false; }`.
            The task's Git host connection can receive a push report for a repo of a tracked flake input. That report can also make `include_flake_inputs = true` start an update of the task's flake inputs. Use
            the branch for that input as the push target, or the default branch of the repository
            for an input with no branch.
          - `reporter_pull_request` takes
            `{ branches = [ ]; actions = [ "opened" "synchronize" "reopened" ]; require_approval = true; }`.
          - Configure `reporter_pull_request_comment` with `{ word = "nightly"; branches = [ ]; }`. A user with write permission can fire the trigger with a `/gradient trigger nightly` comment on the pull request. Use `branches` to filter the target branch of the pull request.
          - `time` can receive `{ cron = "0 2 * * *"; branch = "main"; }` in UTC. There are 5
            fields in `cron` (`min hour dom mon dow`, seconds are `0`) or 6 fields
            (`sec min hour dom mon dow`). The default for `branch` is remote HEAD.
          - `post_request` takes `{ branch = "main"; }`. A POST request to `/api/v1/hooks/trigger/<id>` with the trigger secret fires the trigger and `branch` defaults to the remote HEAD.
          - The value of `nix_channel_polling` is `{ interval_secs = 3600; branch = "main"; }`. This setting can check all Nix channels of the project. A channel with a newer tarball can trigger evaluation of the unchanged head of `branch`. `enable_nix_channels` is a requirement for the project.

          Empty `branches`, `tags` and `actions` lists match everything.

          `polling`, `post_request`, `reporter_push` and `reporter_pull_request` also accept `include_paths` and `exclude_paths`. These are lists of path patterns relative to the repository root, such as `[ "src/*" ]`. `*` can match any text with `/`. These triggers start an evaluation only for commits that change files that match `include_paths` and match no pattern in `exclude_paths`. The default is an empty list. All commits match.

          `require_approval` defaults to `true` for pull request triggers. It parks
          evaluations of pull requests from contributors without write access on the Git host. A
          maintainer releases them with "Approve and run" on the GitHub check or a
          `/gradient approve` or `/gradient run` comment. `false` runs every pull request
          build automatically.
        '';
      };

      active = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the trigger is active. Gradient keeps inactive triggers but never fires them automatically.";
      };

      is_default = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether the trigger is the default trigger of the task. The "Start Evaluation" button
          and the evaluate API fire the default trigger. At most one trigger of a task sets this
          flag, and the first trigger is the default when none does.
        '';
      };

      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Trigger UUID. Set the value to `null` so the server can generate a UUID. Set this value before the first deploy to learn `post_request` trigger URL `/api/v1/hooks/trigger/<id>` ahead of time. The URL can stay the same after a config change and with a new database. The URL can change on every state apply run after a config change if the ID stayed unset. The server can't accept a value that another task already set, or a value for a trigger that already had a config with another ID. Generate a UUID with {command}`uuidgen`.
        '';
      };

      secret_file = mkOption {
        type = types.nullOr secretFilePathType;
        default = null;
        description = ''
          This file is the source of the secret for this trigger. The sender of a POST request can prove the secret with `Authorization: Bearer <secret>` (HMAC signature headers for GitHub, Gitea, and Forgejo) or `X-Gitlab-Token`. Gradient can read this file as a systemd credential and store the secret in encrypted form. This file is mandatory for the post_request type. Other types don't accept the file. An empty file can make state apply fail. Generate a secret with {command}`openssl rand -hex 32`.
        '';
      };
    };
  });

  actionType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = ''
          Action name, unique within the task. Renaming it creates a new action and deletes the
          old one on the next state apply.
        '';
      };

      type = mkOption {
        type = types.enum [
          "send_mail"
          "send_web_request"
          "open_pr"
          "send_matrix_message"
          "send_slack_message"
          "start_evaluation"
        ];
        description = "Action kind, determining the expected `config`.";
      };

      active = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the action is active. Gradient keeps inactive actions but never fires them.";
      };

      events = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Events that the action can subscribe to.";
      };

      config = mkOption {
        type = types.attrs;
        example = literalExpression ''
          { recipients = [ "ops@example.com" ]; }
        '';
        description = ''
          Type-specific configuration. Its shape depends on `type`.

          - `send_mail` takes
            `{ recipients = [ "ops@example.com" ]; subject_template = null; }`.
          - `send_web_request` takes
            `{ url = "https://hooks.example.com/gradient"; token_file = "/etc/gradient/secrets/<name>-token"; }`.
          - `send_matrix_message` takes
            `{ homeserver = "https://matrix.example.org"; room_id = "!abc:example.org"; access_token_file = "/etc/gradient/secrets/<name>-matrix"; }`.
            The room must be unencrypted and joined by the token's user.
          - `send_slack_message` takes
            `{ webhook_url_file = "/etc/gradient/secrets/<name>-slack"; }`, the file holding the
            incoming webhook URL.
          - `open_pr` opens a pull request on the Git host with the result of a generator.
            Pull requests go through the task's `git_host_connection`, which needs `reports_status = true`.
            It takes the following fields.
            - `generator` (string, default `"flake_lock"`) chooses the change generator.
              `flake_lock` updates {file}`flake.lock`. `exec_tree` opens the
              {file}`gradient/tree.patch` output of an exec job once the job completes, with
              `{entry_point}` and `{job}` as placeholders in the branch and templates.
            - `granularity` (string, default `"per_run"`) is `"per_run"` for one pull request
              with every input update or `"per_input"` for one per updated input.
            - `verify_gate` (string, default `"build"`) is `"none"`, `"eval"` or `"build"`. The
              action opens the pull request only once the generated change passes that stage.
            - `branch_pattern` (string, default `"gradient/flake-lock-update"`) is the branch the
              pull request is opened from. It must contain the `{input}` placeholder for
              `per_input`, substituted with each input name.
            - `title_template` (string, optional) is the template of the pull request title.
            - `body_template` (string, optional) is the template of the pull request body.
            - `update_existing` (bool, default `true`) force-pushes new contents to an open
              pull request of the same branch instead of opening a duplicate.

          - `start_evaluation` takes `{ task = "deploy"; }`, naming a task of the same
            project and starts an evaluation of that task's head commit on each subscribed
            event. An exec job event links the new evaluation to the job.

          A `send_web_request` action without `token_file` sends unauthenticated requests.
          The secret files (`token_file`, `access_token_file`, `webhook_url_file`) come from systemd credentials `gradient_action_<project>_<task>_<action>_<field>`. The server crypt key can encrypt them for storage.
        '';
      };
    };
  };

  cacheMemberType = types.submodule {
    options = {
      user = mkOption {
        type = types.str;
        description = "User name, resolved when the state is applied.";
      };
      role = mkOption {
        type = types.str;
        description = ''
          Role name: a built-in `Admin`, `Write` or `View`, or a custom role of this cache.
        '';
      };
    };
  };

  projectHttpsGitCredentialType = types.submodule {
    options = {
      host = mkOption {
        type = types.str;
        example = "git.example.com:8443";
        description = "Only a hostname with an optional port (for example `github.com` or `git.example.com:8443`). URLs, usernames, paths, and IPv6 addresses are invalid.";
      };
      username = mkOption {
        type = types.str;
        example = "x-access-token";
        description = "The username for the host. Forges that authenticate with tokens often accept any non-empty name, such as `x-access-token` on GitHub and `oauth2` on GitLab.";
      };
      password_file = mkOption {
        type = secretFilePathType;
        description = "A file with a password or access token.";
      };
    };
  };

  projectMemberType = types.submodule {
    options = {
      user = mkOption {
        type = types.str;
        description = "Username to grant membership to. Specify a user declared in `users`.";
      };
      role = mkOption {
        type = types.str;
        description = ''
          Role name: a built-in `Admin`, `Write` or `View`, or a custom role of the same project
          declared in {option}`services.gradient.state.roles`.
        '';
      };
    };
  };

  teamMemberType = types.submodule {
    options = {
      user = mkOption {
        type = types.str;
        description = "User name, resolved when the state is applied.";
      };
      role = mkOption {
        type = types.enum [ "Admin" "Member" ];
        default = "Member";
        description = "Role in the team. Admins manage members, workers, grants and requests.";
      };
    };
  };

  teamType = types.submodule ({ name, ... }: {
    options = {
      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          UUID of the team. Use the UUID of an existing team to rename that team, or to take over a team that a user created. The server can generate a UUID with `null`. A takeover without this value only logs a warning in this release and fails in the next release. Find the UUID in the `GET /api/v1/admin/state` export.
        '';
      };
      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = ''
          Team name. The settings of a team managed here cannot be changed through the API, while
          other members and workers can still be added there.
        '';
      };
      display_name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Display name of the team.";
      };
      members = mkOption {
        type = types.listOf teamMemberType;
        default = [ ];
        description = ''
          Users in the team. The next state apply removes members the state declared before and no
          longer lists. Members added through the API,
          {option}`services.gradient.state.teams.<name>.oidc_group` or
          {option}`services.gradient.state.teams.<name>.scim_group` stay.
        '';
      };
      oidc_group = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "platform-team";
        description = ''
          OIDC group whose members join the team on sign-in and leave it once the group is gone
          from their `groups` claim. A missing claim changes nothing. The `groups` scope is required.
        '';
      };
      scim_group = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "acme-eng";
        description = "SCIM group mapped onto the team's members.";
      };
      new_projects = {
        users = mkOption {
          type = types.bool;
          default = false;
          description = "Whether projects that belong to this team grant `new_projects.role` to users on this team. The UI label is \"Default role of members on team projects\".";
        };
        workers = mkOption {
          type = types.bool;
          default = false;
          description = "Whether new projects get the workers of this team, regardless of the project owner.";
        };
        role = mkOption {
          type = types.nullOr (types.enum [ "Admin" "Write" "View" ]);
          default = null;
          description = "Project role for users of the team in projects that belong to the team.";
        };
      };
    };
  });

  projectTaskRepoType = types.submodule {
    options = {
      repository = mkOption {
        type = types.str;
        example = "https://github.com/acme/web";
        description = "URL of the Git repository, without user name or password.";
      };

      git_host_connection = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "The name of the Git host connection for all tasks from this repository. A push event on the connection can start a sync. Only a manual sync can update tasks with `null`.";
      };
    };
  };

  projectTeamType = types.submodule {
    options = {
      team = mkOption {
        type = types.str;
        description = "Team granted on the project.";
      };
      role = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Role of the team's users: a built-in `Admin`, `Write` or `View`, or a custom role of the
          project. Required when `users` is true.
        '';
      };
      users = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the team's users get `role` on the project.";
      };
      workers = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the team's workers take the project's jobs.";
      };
    };
  };

  cacheTeamType = types.submodule {
    options = {
      team = mkOption {
        type = types.str;
        description = "Team granted on the cache.";
      };
      role = mkOption {
        type = types.str;
        description = "Role of the team's users: `Admin`, `Write`, `View` or a custom role of the cache.";
      };
    };
  };

  cacheProjectType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "The name of a project with a subscription to this cache.";
      };
      mode = mkOption {
        type = types.enum [ "ReadWrite" "ReadOnly" "WriteOnly" ];
        default = "ReadWrite";
        description = "Subscriptions have an access mode. A project can pull and push in ReadWrite mode. ReadOnly mode: pull only. WriteOnly mode: push only.";
      };
      sign_outputs = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = ''
          Projects can push outputs to a cache. This option can set whether those outputs carry a signature with the cache key. Nix clients outside the cache don't trust unsigned paths, so those outputs stay private even in a public cache. Another signing subscription can push a path as well and those paths still get a signature.
          Omitted values (`null`) follow the mode. `ReadWrite` and `WriteOnly` sign outputs. `ReadOnly` outputs stay unsigned. `ReadOnly` subscriptions cannot set `true`.
        '';
      };
    };
  };

  cacheRoleType = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "Custom role name, distinct from the built-in roles.";
      };
      permissions = mkOption {
        type = types.listOf types.str;
        description = ''
          Cache permissions granted by the role: `viewCache`, `readStore`, `writeStore`,
          `manageCacheSettings`, `manageCacheKeys`, `manageUpstreamCaches`, `manageCacheMembers`,
          `manageCacheRoles`, `manageCacheSubscriptions`, `manageCacheWebhooks`, `manageCacheNotices` or `deleteCache`.
        '';
      };
    };
  };

  cacheType = types.submodule ({ config, name, ... }: {
    options = {
      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Cache UUID. Set the value to `null` to let the server generate a UUID. Set the value to keep the cache and its stored paths after a rename. A rename can use only the existing UUID of the cache to keep that cache. Find that UUID in the danger zone on the settings page. Use a new UUID from {command}`uuidgen` for a new cache only. A rename with a new UUID can create a new cache and delete the old cache. The cache URL and the signing key name change with the rename. The server can reject a value in conflict with an existing cache of the same name.
        '';
      };

      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Unique cache name.";
      };

      display_name = mkOption {
        type = types.str;
        default = config.name;
        defaultText = "config.name";
        description = "Display name of the cache.";
      };

      description = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Description of the cache. Set to `null` to leave it empty.";
      };

      active = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the cache is active. The UI can toggle this value, and the next server start restores it.";
      };

      priority = mkOption {
        type = types.ints.positive;
        default = 10;
        description = ''
          Priority advertised in {file}`nix-cache-info`. Nix queries caches with a lower value
          first.
        '';
      };

      local_priority = mkOption {
        type = types.nullOr types.int;
        default = null;
        description = ''
          Priority advertised in {file}`nix-cache-info` to clients within
          {option}`services.gradient.http.localIps`. `null` or `0` disables the override.
        '';
      };

      max_storage_gb = mkOption {
        type = types.ints.unsigned;
        default = 0;
        description = ''
          Storage limit for the cache (GB). Only stored NAR files count toward the limit. New
          evaluations of a project wait while free space across all writable caches in that
          project is below 10 MiB. Builds for the project can't upload outputs at the same time.
          Uploads to this cache fail when free space is less than the upload size plus 10 MiB.
          Use `0` to disable the limit.
        '';
      };

      pull_through = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether Nix clients receive paths from the upstream caches through this cache. Caches
          without pull-through only deliver the paths they hold. Builds still substitute from
          the upstream caches.
        '';
      };

      signing_key_file = mkOption {
        type = secretFilePathType;
        description = "File containing the Nix cache signing key.";
      };

      projects = mkOption {
        type = types.listOf (types.coercedTo types.str (name: { inherit name; }) cacheProjectType);
        default = [ ];
        description = "Projects with a subscription to this cache. Names that reference only a project subscribe with ReadWrite and signed outputs. The server can lock these subscriptions. The web UI and API can't change or delete them.";
      };

      upstream_caches = mkOption {
        type = types.listOf upstreamType;
        default = [{
          type = "external";
          display_name = "cache.nixos.org";
          url = "https://cache.nixos.org";
          public_key = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
        }];
        example = literalExpression ''
          [
            {
              type = "external";
              display_name = "cache.nixos.org";
              url = "https://cache.nixos.org";
              public_key = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
            }
            {
              type = "internal";
              cache_name = "other-cache";
              mode = "ReadOnly";
            }
          ]
        '';
        description = ''
          Upstream caches used as substituters: internal Gradient caches or external Nix binary
          caches.
        '';
      };

      members = mkOption {
        type = types.nullOr (types.listOf cacheMemberType);
        default = null;
        description = ''
          Users with direct roles on this cache. Existing memberships stay unchanged with `null`. Use the list as the only source of truth, even when empty. All memberships outside the list disappear at the next state apply. Users in `created_by` always keep the Admin role.
        '';
      };

      teams = mkOption {
        type = types.listOf cacheTeamType;
        default = [ ];
        description = ''
          Teams granted on this cache. The next state apply removes grants declared here before
          and no longer listed. Grants from the API stay.
        '';
      };

      owner_team = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "The team with ownership of the cache. If `null`, the cache can have no owner team.";
      };

      roles = mkOption {
        type = types.listOf cacheRoleType;
        default = [];
        description = "Custom roles of this cache.";
      };

      public = mkOption {
        type = types.bool;
        default = false;
        description = "Whether the cache is available to all projects.";
      };

      created_by = mkOption {
        type = types.str;
        description = "User name of the cache's creator.";
      };
    };
  });

  workerType = types.submodule ({ name, ... }: {
    options = {
      display_name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "Display name of the worker.";
      };

      worker_id = mkOption {
        type = types.str;
        example = "123e4567-e89b-12d3-a456-426614174000";
        description = ''
          Worker identity. It must match {option}`services.gradient.worker.id` on the worker host.
        '';
      };

      url = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "wss://worker.example.com/proto";
        description = ''
          WebSocket URL on which the worker accepts server connections. With a URL set, the
          server connects to the worker. `null` lets the worker connect to the server.
        '';
      };

      projects = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "acme-corp" "globex" ];
        description = ''
          Projects the worker is registered under, one registration per project. Leave it empty for a
          team worker.
        '';
      };

      team = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "platform";
        description = ''
          Team owning this worker. A team worker can build for every project granting the team's
          workers. Mutually exclusive with `projects`.
        '';
      };

      token_file = mkOption {
        type = secretFilePathType;
        description = "File containing the worker's authentication token.";
      };

      created_by = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          User name of the registration's creator. `null` leaves it unattributed, as for a
          worker a host provisions for itself.
        '';
      };

      enable_network = mkOption {
        type = types.bool;
        default = true;
        description = "Whether to grant this registration the worker's `network` capability.";
      };

      enable_secrets = mkOption {
        type = types.bool;
        default = true;
        description = "Whether to grant this registration the worker's `secrets` capability.";
      };

      enable_exec = mkOption {
        type = types.bool;
        default = false;
        description = "Whether to grant this registration the worker's `exec` capability.";
      };

      enable_eval = mkOption {
        type = types.bool;
        default = true;
        description = "Whether to grant this registration the worker's `eval` capability.";
      };

      enable_build = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether to grant this registration the worker's `build` capability.
        '';
      };

      can_manage_workers = mkOption {
        type = types.bool;
        default = false;
        description = "Whether proxies that sign in with this registration can add workers with the same access rights.";
      };

      max_added_workers = mkOption {
        type = types.ints.between 0 1000;
        default = 50;
        description = "Highest number of workers the proxy can add. Used only with `can_manage_workers`.";
      };

      enabled = mkOption {
        type = types.bool;
        default = true;
        description = "Whether the worker is active. The next server start restores it.";
      };
    };
  });

  localWorkerType = types.submodule {
    imports = workerType.getSubModules;
    options.grant_to_new_projects = mkOption {
      type = types.bool;
      default = false;
      description = "Whether every new project can use the local worker.";
    };
  };

  apiKeyType = types.submodule ({ name, ... }: {
    options = {
      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = "API key name. Keys for different owners can share the same name. Two keys for the same owner need different names.";
      };

      key_file = mkOption {
        type = secretFilePathType;
        description = ''
          File containing the lowercase hex SHA-256 digest of the API token, without its `GRAD`
          prefix. The server only stores and compares hashes. Generate it with
          {command}`printf %s "$TOKEN" | sha256sum | cut -d' ' -f1`.
        '';
      };

      owned_by = mkOption {
        type = types.str;
        description = "Owner of the key is a user name, `project:<name>` for keys that belong to a project, or `cache:<name>` for keys that belong to a cache. Project keys and cache keys have no user. A project key can access only its own project and the caches linked to that project. A cache key can access only its own cache. Grant permissions only in `projects` and `caches`.";
      };

      permissions = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "viewProject" "triggerEvaluation" ];
        description = ''
          Set the permissions for the key on all projects where the owner is a member. Use camelCase identifiers such as `viewProject`, `triggerEvaluation`, `editTask` and `manageMembers`. All of them appear in `GET /user/keys/permissions`. Non-empty lists always receive `viewProject` from Gradient. Keys need at least one entry in one of `permissions`, `cache_permissions`, `projects`, or `caches`. Server-wide permissions belong only here. Only keys without `projects` and `caches` entries can have server-wide permissions. A key with `createProject` can create projects. A key with `readSuperuser` can use the owner's superuser rights on GET, HEAD and OPTIONS requests. The same key with `writeSuperuser` can use those rights on all other requests. Superuser rights also need `superuser = true` on the owner. A shell, console and port forward for an exec job need `openJobTerminal`. Starting an exec job by hand, Run again and Keep VM running need `runExecJob`. Workers with secrets, terminals of jobs with secrets and repository changes of an exec task in a project with secrets need `useSecrets`.
        '';
      };

      cache_permissions = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "readStore" ];
        description = ''
          The cache permission for the key in every cache where the key owner is assigned a role is one of `viewCache`, `readStore`, `writeStore`, `manageCacheSettings`, `manageCacheKeys`, `manageUpstreamCaches`, `manageCacheMembers`, `manageCacheRoles`, `manageCacheSubscriptions`, `manageCacheWebhooks`, `manageCacheNotices` or `deleteCache`. The owner's role in each cache can restrict this permission.
        '';
      };

      projects = mkOption {
        type = types.attrsOf (types.listOf types.str);
        default = { };
        example = { acme-corp = [ "viewProject" "triggerEvaluation" ]; };
        description = ''
          Permissions for a key on a single project. The project name is the key. The lists take identifiers of `permissions` except the server-wide ones. Gradient can append `viewProject`. Owners need to be members of each project.
        '';
      };

      caches = mkOption {
        type = types.attrsOf (types.listOf types.str);
        default = { };
        example = { main-cache = [ "viewCache" "readStore" "writeStore" ]; };
        description = ''
          Cache permissions of a key for a single cache. Use the cache name as the key. A list can contain identifiers of `cache_permissions`. Give the owner read access to each cache.
        '';
      };
    };
  });

  roleType = types.submodule ({ name, ... }: {
    options = {
      id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          UUID of the role. Use the UUID of an existing role to rename that role, or to take over a role that a user created in the same project. The server can generate a UUID with `null`. A takeover without this value only logs a warning in this release and fails in the next release. Find the UUID in the `GET /api/v1/admin/state` export.
        '';
      };
      name = mkOption {
        type = types.str;
        default = name;
        defaultText = "<attrset key>";
        description = ''
          Role name, distinct from the built-in `Admin`, `Write` and `View` and unique within its
          project. Roles managed here cannot be changed through the API.
        '';
      };

      project = mkOption {
        type = types.str;
        description = "Project owning the role. Roles managed here are always project-scoped.";
      };

      permissions = mkOption {
        type = types.listOf types.str;
        example = [ "viewProject" "triggerEvaluation" ];
        description = ''
          Permissions granted by the role, as camelCase identifiers. It must not be empty. Shell, console, port forwarding and SSH logins in exec jobs need `openJobTerminal`. Starting an exec job by hand, Run again and Keep VM running need `runExecJob`. Workers with secrets, terminals of jobs with secrets and repository changes of an exec task in a project with secrets need `useSecrets`.
        '';
      };
    };
  });

  stateType = types.submodule {
    options = {
      validate = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether to check the state option with the server's `--state-validate` flag at
          build time. Schema and reference errors then fail at build time instead of at
          runtime.
        '';
      };

      delete = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether the server can delete users, roles, projects, tasks, products, caches, teams, workers and connections to Git hosts that are no longer declared. Those items stay in the database with `false`. Users and workers become inactive. Users lose superuser privileges.

          Two exceptions stay in the database with `true`. One exception is a user who created a project, task, task action, cache, Webhook, or a connection to a Git host that is still present. The other exception is a role that members or teams still have.

          Projects, tasks and products with published SBOMs are never deleted. They become editable in the UI after removal from the declaration. The server logs a warning with the names and count of published SBOMs.

          Both values delete undeclared API keys.
        '';
      };

      users = mkOption {
        type = types.attrsOf userType;
        default = { };
        description = "Users to create, one entry per user name.";
      };

      projects = mkOption {
        type = types.attrsOf projectType;
        default = { };
        description = "Projects to create, one entry per name.";
      };

      tasks = mkOption {
        type = types.attrsOf taskType;
        default = { };
        description = "Tasks to create, one entry per name.";
      };

      git_host_connections = mkOption {
        type = types.attrsOf gitHostConnectionType;
        default = { };
        example = literalExpression ''
          {
            gitea-prod = {
              owner = "team/acme";
              git_host_type = "gitea";
              secret_file = "/etc/gradient/secrets/acme-gitea-hmac";
              base_url = "https://gitea.example.com";
              access_token_file = "/etc/gradient/secrets/acme-gitea-token";
              reports_status = true;
              created_by = "alice";
            };
            acme-gitlab = {
              owner = "project/acme-corp";
              git_host_type = "gitlab";
              secret_file = "/etc/gradient/secrets/acme-gitlab-hmac";
              created_by = "alice";
            };
            github-acme-corp = {
              owner = "instance";
              git_host_type = "github";
              installation_id = 12345678;
              account_login = "acme-corp";
              reports_status = true;
              created_by = "alice";
            };
          }
        '';
        description = ''
          Git host connections. One entry per label. Gradient can read the secret and token from systemd credentials `gradient_git_host_connection_<label>_secret` and `gradient_git_host_connection_<label>_token`, then encrypt and store both.
        '';
      };

      caches = mkOption {
        type = types.attrsOf cacheType;
        default = { };
        description = "Caches to create, one entry per name.";
      };

      roles = mkOption {
        type = types.attrsOf roleType;
        default = { };
        description = ''
          Custom roles, one entry per role name. They cannot be modified or deleted through the API.
        '';
      };

      api_keys = mkOption {
        type = types.attrsOf apiKeyType;
        default = { };
        description = "API keys to create, one entry per attribute.";
      };

      teams = mkOption {
        type = types.attrsOf teamType;
        default = { };
        description = "Teams, one entry per team name.";
      };

      workers = mkOption {
        type = types.attrsOf workerType;
        default = { };
        example = literalExpression ''
          {
            builder-1 = {
              display_name = "Primary Build Server";
              projects = [ "acme-corp" ];
              token_file = "/etc/gradient/secrets/builder-1-token";
              created_by = "alice";
            };
          }
        '';
        description = ''
          Worker registrations, one entry per worker ID. The token from `token_file` is stored
          hashed and never persisted in plain text.
        '';
      };

      local_worker = mkOption {
        type = types.nullOr localWorkerType;
        default = null;
        internal = true;
        description = "Worker on the host of this server. The other servers on the same database keep it.";
      };
    };
  };

in
{
  options.services.gradient = {
    state = mkOption {
      type = stateType;
      default = { };
      example = literalExpression ''
        {
          users = {
            alice = {
              name = "Alice Johnson";
              email = "alice@example.com";
              password_file = "/etc/gradient/secrets/alice_password";
              email_verified = true;
              superuser = true;
            };
          };
          projects = {
            acme-corp = {
              display_name = "ACME Corporation";
              description = "Main development project";
              private_key_file = "/etc/gradient/secrets/acme_ssh_key";
              created_by = "alice";
            };
          };
          tasks = {
            web-app = {
              project = "acme-corp";
              display_name = "Web Application";
              description = "Main web application";
              repository = "https://github.com/acme-corp/web-app.git";
              wildcard = [ "nixosConfigurations.**.config.system.build.toplevel" ];
              active = true;
              concurrency = "hard_abort";
              created_by = "alice";
              triggers = [
                {
                  type = "polling";
                  config = { interval_secs = 300; };
                }
              ];
            };
          };
          caches = {
            main-cache = {
              display_name = "Main Binary Cache";
              description = "Primary binary cache";
              signing_key_file = "/etc/gradient/secrets/main_cache_key";
              projects = [ "acme-corp" ];
              created_by = "alice";
            };
          };
          roles = {
            releaser = {
              project = "acme-corp";
              permissions = [ "viewProject" "triggerEvaluation" ];
            };
          };
          api_keys = {
            ci-runner = {
              key_file = "/etc/gradient/secrets/ci-runner";
              owned_by = "alice";
              projects.acme-corp = [ "viewProject" "triggerEvaluation" ];
              caches.main-cache = [ "writeStore" ];
            };
          };
        }
      '';
      description = ''
        Declarative Gradient state. The declared state is JSON in the state file.
        Source of this JSON is the NixOS module. The state file is input for the server.
        Available fields are in [state reference](https://gradient.ci/docs/reference/state).
        Fields that name an entry, such as `name`, `username`, `display_name`, default to the attribute name.
        Files in `password_file`, `private_key_file`, `signing_key_file`, `key_file`, `token_file`, `secret_file`, `access_token_file`, `basic_auth_password_file`, `bearer_token_file` and secret files of
        task actions become systemd credentials of the server.
        The server can read `text_file` and `wasm_path` of `sbom` directly, without systemd credentials.
      '';
    };
  };

  config.assertions = let
    bad = flatten (mapAttrsToList (pName: p:
      mapAttrsToList (iName: o: {
        task = pName;
        input = iName;
        valid = (o.url != null) != o.keep_url;
      }) p.flake_input_overrides
    ) config.services.gradient.state.tasks);
    invalid = filter (b: !b.valid) bad;
    requiredOptionNamesByUpstreamCacheType = {
      internal = [ "cache_name" ];
      external = [ "display_name" "url" "public_key" ];
    };
    upstreamCacheNullFieldAssertions = flatten (mapAttrsToList (cacheName: cache:
      imap0 (index: upstream: let
        missing = filter (option: upstream.${option} == null) requiredOptionNamesByUpstreamCacheType.${upstream.type};
      in {
        assertion = missing == [ ];
        message = "services.gradient.state.caches.${cacheName}.upstream_caches.${toString index}: An upstream cache of type `${upstream.type}` needs these values. ${concatMapStringsSep ", " (option: "`${option}`") missing}.";
      }) cache.upstream_caches
    ) config.services.gradient.state.caches);
    readOnlyCacheSubscriptionsWithSignOutputs = flatten (mapAttrsToList (cacheName: cache:
      map (project: { cache = cacheName; project = project.name; })
        (filter (project: project.mode == "ReadOnly" && project.sign_outputs == true) cache.projects)
    ) config.services.gradient.state.caches);
    directSecretFields = [ "token" "access_token" "webhook_url" ];
    taskActionSecretAssertions = flatten (mapAttrsToList (taskName: task: map ({ name, config, ... }: let
      option = "services.gradient.state.tasks.${taskName}.actions.${name}.config";
    in map (field: {
      assertion = config.${field} or null == null;
      message = "${option}: `${field}` puts a secret in the world-readable Nix store. Write the secret to a file and set `${field}_file`.";
    }) directSecretFields ++ map (field: {
      assertion = config.${field} or null == null || secretFilePathType.check config.${field};
      message = "${option}.${field}: this needs to be a string that holds an absolute path outside the Nix store.";
    }) (map (field: "${field}_file") directSecretFields)) task.actions) config.services.gradient.state.tasks);
  in upstreamCacheNullFieldAssertions ++ taskActionSecretAssertions ++ map (b: {
    assertion = false;
    message = ''
      services.gradient.state.tasks.${b.task}.flake_input_overrides.${b.input}: \
      Set either `url` (string) or `keep_url = true`, not both.
    '';
  }) invalid ++ map (s: {
    assertion = false;
    message = "services.gradient.state.caches.${s.cache}.projects (${s.project}): A ReadOnly subscription can't sign outputs. Change the mode to ReadWrite first.";
  }) readOnlyCacheSubscriptionsWithSignOutputs;
}
