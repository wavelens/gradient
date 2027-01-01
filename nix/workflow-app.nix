/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ self, nixpkgs }:
{ system ? "x86_64-linux", runner, workflow, repository, event ? "push", gradient ? { } }:
let
  pkgs = nixpkgs.legacyPackages.${system};
  inherit (pkgs) lib;

  gitHostBaseUrl = lib.head (
    let match = builtins.match "(https://.+)/[^/]+/[^/]+" repository;
    in if match != null then match else throw "mkWorkflowApp: pass the full https address of the repository as repository. Example: https://git.example.org/team/project."
  );

  giteaCompatible = package: command: instanceOption: {
    packages = [ package ];
    script = ''
      options=(--workflows "$workflow" --event "$event" ${instanceOption} ${lib.escapeShellArg gitHostBaseUrl})
      jobs=$(${command} exec --list "''${options[@]}" "$@")
      if [ "$(wc -l <<< "$jobs")" -lt 2 ]; then
        echo "No job in $workflow starts on the $event event." >&2
        exit 1
      fi
      ${command} exec "''${options[@]}" "''${secrets[@]}" "$@"
    '';
  };

  ciStartCommands = {
    forgejo = giteaCompatible pkgs.forgejo-runner "forgejo-runner" "--forgejo-instance";
    gitea = giteaCompatible pkgs.gitea-actions-runner "gitea-runner" "--gitea-instance";

    github = {
      packages = [ pkgs.act ];
      script = ''
        act "$event" --workflows "$workflow" \
          --github-instance ${lib.escapeShellArg (lib.removePrefix "https://" gitHostBaseUrl)} \
          --platform ubuntu-latest=catthehacker/ubuntu:act-latest \
          --platform ubuntu-24.04=catthehacker/ubuntu:act-24.04 \
          --platform ubuntu-22.04=catthehacker/ubuntu:act-22.04 \
          --artifact-server-path "$TMPDIR/artifacts" \
          "''${secrets[@]}" "$@" < /dev/null 2>&1 | tee "$TMPDIR/act.log"
        if grep --quiet "Skipping unsupported platform" "$TMPDIR/act.log"; then
          echo "act skipped at least one job because its runs-on label has no container image. Add the label to gradient.args as -P <label>=<image>." >&2
          exit 1
        fi
      '';
    };

    gitlab = {
      packages = [ pkgs.gitlab-ci-local pkgs.jq ];
      script = ''
        # gitlab-ci-local can expand variables inside each secret value. Two dollar signs represent one literal dollar sign.
        jq --null-input '$ENV | with_entries(select(.key | startswith("GRADIENT_SECRET_")) | {
          key: (.key | ltrimstr("GRADIENT_SECRET_")),
          value: { type: "variable", values: { "*": (.value | gsub("\\$"; "$$")) } }
        })' > "$TMPDIR/variables.yml"
        options=(--file "$workflow" --variables-file "$TMPDIR/variables.yml" --variable "CI_PIPELINE_SOURCE=$event" --ignore-predefined-vars CI_PIPELINE_SOURCE
          --evaluate-rule-changes=false --state-dir .git/gitlab-ci-local --no-shell-executor-no-image --no-artifacts-to-source)
        gitlab-ci-local "''${options[@]}" --preview > "$TMPDIR/preview.yml"
        if grep --quiet --extended-regexp '^  (only|except):' "$TMPDIR/preview.yml"; then
          echo "only or except appear in $workflow. gitlab-ci-local can't read either one, so all jobs run. Use rules instead." >&2
          exit 1
        fi
        gitlab-ci-local "''${options[@]}" "$@" 2>&1 | tee "$TMPDIR/gitlab.log"
        if ! grep --quiet " starting " "$TMPDIR/gitlab.log"; then
          echo "No job in $workflow starts on the $event event." >&2
          exit 1
        fi
      '';
    };
  };

  inherit (ciStartCommands.${runner} or (throw "mkWorkflowApp: runner must be one of ${lib.concatStringsSep ", " (lib.attrNames ciStartCommands)}, not ${runner}")) packages script;

  program = pkgs.writeShellApplication {
    name = "${runner}-workflow";
    runtimeInputs = [ pkgs.coreutils pkgs.git pkgs.gnugrep ] ++ packages;
    text = ''
      workflow=${lib.escapeShellArg workflow}
      event=${lib.escapeShellArg event}
      branch_name=gradient-exec
      export TMPDIR="$HOME/.cache"
      mkdir -p "$TMPDIR"

      cd "$(git rev-parse --show-toplevel)"
      # The tools guess a branch named master for a detached commit. That guess can start a step for deployment from the main branch on a pull request.
      git symbolic-ref --quiet HEAD > /dev/null || git switch --quiet --force-create "$branch_name"
      git remote get-url origin > /dev/null 2>&1 || git remote add origin ${lib.escapeShellArg repository}

      secrets=()
      for variable in "''${!GRADIENT_SECRET_@}"; do
        secrets+=(--secret "''${variable#GRADIENT_SECRET_}=''${!variable}")
      done

      ${script}
    '';
  };
in {
  type = "app";
  program = lib.getExe program;
  meta.gradient = {
    network = true;
    memoryMb = 4096;
    diskMb = 20480;
    image.config.system.build.gradientGuest = self.lib.mkWorkerImage {
      inherit system;
      modules = [ ./modules/workflow-docker.nix ];
    };
  } // gradient;
}
