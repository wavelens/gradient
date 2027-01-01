/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ self, pkgs, ... }: let
  inherit (pkgs) lib;

  args = {
    forgejo = [ "--image" "workflow-test:latest" ];
    gitea = [ "--image" "workflow-test:latest" ];
    github = [ "--pull=false" "-P" "ubuntu-latest=workflow-test:latest" ];
    gitlab = [ "--pull-policy" "if-not-present" "--default-image" "workflow-test:latest" "--helper-image" "workflow-test:latest" ];
  };

  workflowsOf = runner: let
    directory = if runner == "gitlab" then "gitlab" else "actions";
  in map (name: "${directory}/${name}") (lib.attrNames (builtins.readDir (./. + "/${directory}")));

  commands = lib.mapAttrs (runner: runnerArgs: lib.genAttrs (workflowsOf runner) (workflow:
    "${(self.lib.mkWorkflowApp {
      inherit runner workflow;
      inherit (pkgs.stdenv.hostPlatform) system;
      repository = "https://git.example.org/team/repo.git";
    }).program} ${lib.escapeShellArgs runnerArgs}"
  )) args;

  containerImage = pkgs.dockerTools.buildLayeredImage {
    name = "workflow-test";
    tag = "latest";
    contents = with pkgs; [ bashInteractive coreutils gnugrep gnutar nodejs-slim rsync dockerTools.usrBinEnv dockerTools.fakeNss ];
    extraCommands = "mkdir -m 1777 tmp";
    config.Env = [ "PATH=/bin" ];
  };
in {
  value = pkgs.testers.runNixOSTest {
    name = "gradient-offline-workflow";
    globalTimeout = 1200;

    nodes.guest = { lib, ... }: {
      imports = [ ../../../modules/guest.nix ../../../modules/workflow-docker.nix ];

      gradient.guest.enable = true;
      networking.hostName = lib.mkForce "guest";
      systemd.services.gradient-guest-agent.enable = false;
      virtualisation = {
        cores = 2;
        memorySize = 4096;
        emptyDiskImages = [ 8192 ];
      };
    };

    testScript = ''
      import json

      commands = json.loads(r"""${builtins.toJSON commands}""")
      actions_directory = "${./actions}"
      gitlab_directory = "${./gitlab}"
      container_image = "${containerImage}"
    '' + builtins.readFile ./test.py;
  };
}
