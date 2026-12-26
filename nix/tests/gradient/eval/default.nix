/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, ... }: let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;

  derivationsFlake = pkgs.replaceVars ./flake_repository_derivations.nix { inherit system; };

  workerToken = "C9ve6tvVONhtbRzFks56HQlYQotlRmXel/5NFLk/HjbSFGc+IZjCGfxegW2NKpY5";
  workerIds = {
    machine = "89df999c-3918-4a6c-a14b-03120681d2aa";
    builder = "59ef7e61-22d3-49d3-b0d0-5529b84334ac";
  };

  workerModule = capabilities: { pkgs, ... }: {
    imports = [ ../../../modules/gradient-worker ];

    nix = {
      package = pkgs.gradient-nix;
      settings.experimental-features = [ "dynamic-derivations" "impure-derivations" ];
    };
    services.gradient.worker = {
      enable = true;
      inherit capabilities;
    };
  };

  topo = import ../../harness/topologies/direct.nix {
    inherit lib;
    token = workerToken;
    workers = {
      machine = {
        id = workerIds.machine;
        module = workerModule { eval = true; build = false; };
      };
      builder = {
        id = workerIds.builder;
        module = workerModule { eval = false; build = true; };
      };
    };
  };
in
assert import ../../harness/contract.nix { inherit lib; topology = topo; workers = workerIds; };
{
  value = pkgs.testers.runNixOSTest ({ pkgs, lib, ... }: {
    name = "gradient-eval";
    globalTimeout = 1800;

    defaults = {
      networking.firewall.enable = false;
      documentation.enable = false;
      nix.settings.substituters = lib.mkForce [ ];
      virtualisation = {
        cores = 2;
        memorySize = 2048;
        writableStore = true;
      };
    };

    nodes = {
      machine = { pkgs, ... }: {
        imports = [ topo.nodes.machine ];
        nix.settings.max-jobs = 0;
        environment.systemPackages = [ pkgs.git ];
      };

      inherit (topo.nodes) builder;

      server = { pkgs, ... }: {
        imports = [ ../../../modules/gradient.nix ../../harness/server-secrets.nix ];

        environment = {
          systemPackages = [ pkgs.curl ];
          etc."gradient/secrets/worker_token".text = workerToken;
        };

        services = {
          postgresql.package = pkgs.postgresql_19;

          gradient = {
            enable = true;
            domain = "server";
            useTls = false;
            frontend.enable = false;
            postgres.enable = true;
            proto.public = true;
            log.level.default = "debug";
            outbound.allowedNonPublicNetworkTargets = [ "server" ];

            state = {
              users.admin = {
                email = "admin@example.com";
                password_file = "/etc/gradient/secrets/admin_password";
                superuser = true;
              };

              projects.project = {
                private_key_file = "/etc/gradient/secrets/project_ssh_key";
                created_by = "admin";
              };

              tasks.derivations = {
                project = "project";
                repository = "git://server/derivations";
                created_by = "admin";
                triggers = [{
                  type = "polling";
                  active = false;
                  config.interval_secs = 3600;
                }];
              };

              caches.main = {
                signing_key_file = "/etc/gradient/secrets/main_cache_key";
                projects = [ "project" ];
                created_by = "admin";
              };

              workers = lib.mapAttrs (_: id: {
                worker_id = id;
                projects = [ "project" ];
                token_file = "/etc/gradient/secrets/worker_token";
                created_by = "admin";
              }) topo.upstreamPeers;
            };
          };

          gitDaemon = {
            enable = true;
            basePath = "/var/lib/git";
            exportAll = true;
          };
        };

        systemd.tmpfiles.rules = [ "d /var/lib/git 0755 git git" ];
      };
    };

    testScript = { nodes, ... }:
      let
        worker = "${lib.getExe' pkgs.gradient "gradient-worker"}";
        git = "${lib.getExe pkgs.git}";
        nix = "${lib.getExe pkgs.nix}";
      in
      ''
      import base64
      import json

      REPO = "git+file:///root/fixture"

      def banner(msg):
          print(f"\n=== {msg} ===")

      start_all()
      machine.wait_for_unit("multi-user.target")

      banner("Stage fixture flake")
      machine.succeed("install -Dm644 ${./fixture.nix} /root/fixture/flake.nix")
      machine.succeed("${git} -C /root/fixture init -q")
      machine.succeed("${git} -C /root/fixture config user.email t@t && ${git} -C /root/fixture config user.name t")
      machine.succeed("install -Dm644 ${./secrets/train.yaml} /root/fixture/secrets/train.yaml")
      machine.succeed("${git} -C /root/fixture add flake.nix secrets/train.yaml")
      machine.succeed("${git} -C /root/fixture commit -qm fixture")
      machine.succeed("${nix} flake lock /root/fixture")
      machine.succeed("${git} -C /root/fixture add -A && ${git} -C /root/fixture commit -qm lock --allow-empty")

      # The hidden `--eval-driver` harness is reading JSON-line requests.
      # It is passing them through the real binary transport to a real subprocess.
      # Shutdown is producing no response line.
      banner("Run eval-worker via --eval-driver")
      requests = [
          {"op": "list", "repository": REPO, "wildcards": ["packages.x86_64-linux.**"]},
          {"op": "list", "repository": REPO, "wildcards": ["packages.x86_64-linux.*"]},
          {"op": "list", "repository": REPO,
           "wildcards": ["packages.x86_64-linux.**", "!packages.x86_64-linux.cowsay"]},
          {"op": "list", "repository": REPO, "wildcards": ["apps.x86_64-linux.*"]},
          {"op": "fingerprint", "repository": REPO},
          {"op": "shutdown"},
      ]
      DRIVER = (
          "HOME=/root GRADIENT_WORKER_SERVER_URL=ws://dummy/proto "
          "GRADIENT_WORKER_EVAL_CACHE_DIR=/root/eval-cache "
          "${worker} --eval-driver"
      )

      def drive(tag, requests=requests):
          payload = "".join(json.dumps(r) + "\n" for r in requests)
          b64 = base64.b64encode(payload.encode()).decode()
          machine.succeed(f"echo {b64} | base64 -d > /root/reqs-{tag}.jsonl")

          status, _ = machine.execute(
              f"start=$(date +%s%3N); {DRIVER} /root/reqs-{tag}.jsonl"
              f" > /root/out-{tag}.jsonl 2> /root/eval-{tag}.log; rc=$?;"
              f" echo $(( $(date +%s%3N) - start )) > /root/ms-{tag}; exit $rc"
          )
          print(machine.succeed(f"cat /root/out-{tag}.jsonl || true"))
          print(machine.succeed(f"cat /root/eval-{tag}.log || true"))
          assert status == 0, f"eval driver ({tag}) exited {status}; see the log above"

          out = machine.succeed(f"cat /root/out-{tag}.jsonl").splitlines()
          responses = [json.loads(l) for l in out if l.strip()]
          expected = len(requests) - 1
          assert len(responses) == expected, f"expected {expected} responses, got {len(responses)}: {responses}"
          return responses, int(machine.succeed(f"cat /root/ms-{tag}").strip())

      responses, cold_ms = drive("cold")

      banner("Assert wildcard parity")
      hello = "packages.x86_64-linux.hello"
      cowsay = "packages.x86_64-linux.cowsay"

      nested = [{"pattern": "packages.x86_64-linux.nested.*", "only": ["inner"]}]

      assert responses[0]["kind"] == "list_ok", responses[0]
      deep = {it["attr"] for it in responses[0]["items"]}
      assert deep == {hello, cowsay}, f"trailing-** mismatch: {deep}"
      assert responses[0]["deferred"] == nested, f"nested set not deferred: {responses[0]}"

      star = {it["attr"] for it in responses[1]["items"]}
      assert star == {hello, cowsay}, f"trailing-* mismatch: {star}"

      excluded = {it["attr"] for it in responses[2]["items"]}
      assert excluded == {hello}, f"exclusion mismatch: {excluded}"
      assert responses[2]["deferred"] == nested, f"nested set not deferred: {responses[2]}"

      banner("Assert resolved paths + per-attr isolation")
      items = {it["attr"]: it for it in responses[0]["items"]}

      h = items[hello]
      assert h.get("error") is None and h.get("drv_path", "").endswith(".drv"), h

      boom_errors = [e for e in responses[0]["errors"] if e["attr"] == "packages.x86_64-linux.boom"]
      assert boom_errors and boom_errors[0]["message"], f"boom must isolate as a per-attr error: {responses[0]['errors']}"

      banner("Assert an import from derivation reaches the parent")
      ifd_errors = [e for e in responses[0]["errors"] if e["attr"] == "packages.x86_64-linux.imported"]
      refusal = "import from derivation is not available during the eval driver"
      assert ifd_errors and refusal in ifd_errors[0]["message"], f"the driver must refuse the import: {responses[0]['errors']}"

      banner("Assert every app is a leaf and a plain app builds its program")
      assert responses[3]["kind"] == "list_ok", responses[3]
      apps = {it["attr"].rsplit(".", 1)[1]: it for it in responses[3]["items"]}
      assert set(apps) == {"curl", "plain", "outside", "trainer"}, f"app leaves mismatch: {sorted(apps)}"
      assert apps["plain"]["drv_path"].endswith("-check.drv") and apps["plain"].get("exec") is None, apps["plain"]
      curl = apps["curl"]["exec"]
      assert curl["program_drv"].endswith("-check.drv"), curl
      assert json.loads(curl["block"]) == {"network": True, "devices": ["gpu:h100:8"]}, curl
      assert curl["sops"][0]["path"] == "secrets/train.yaml", curl
      assert curl["sops"][0]["content"] == open("${./secrets/train.yaml}").read(), curl
      assert "is not a store path" in apps["outside"].get("error", ""), apps["outside"]
      assert apps["trainer"]["exec"]["image_drv"].endswith(".drv"), apps["trainer"]

      banner("Assert fingerprint matches the eval-cache filename")
      assert responses[4]["kind"] == "fingerprint_ok", responses[4]
      fp = responses[4].get("fingerprint")
      assert fp, f"expected a fingerprint for the committed flake, got {fp}"
      machine.succeed(f"test -f /root/eval-cache/eval-cache-v6/{fp}.sqlite")

      # A re-eval paying the fixture's seconds of evaluation again has read nothing back (#657).
      # The fingerprint must match too. A different key would be a cold blob the timing cannot reveal.
      banner("Assert the second eval starts warm off the eval cache")
      warm, warm_ms = drive("warm")
      assert warm[4].get("fingerprint") == fp, f"fingerprint moved: {fp} -> {warm[4].get('fingerprint')}"

      warm_items = {it["attr"]: it for it in warm[0]["items"]}
      assert warm_items[hello].get("drv_path") == h["drv_path"], f"warm resolve disagrees: {warm_items[hello]}"

      print(f"cold={cold_ms}ms warm={warm_ms}ms")
      assert warm_ms * 2 < cold_ms, f"second eval was not warm: cold={cold_ms}ms warm={warm_ms}ms"

      banner("Assert a fetched source keeps its commit")
      source = json.loads(machine.succeed(f"${nix} flake archive --json {REPO}"))["path"]
      commit = machine.succeed("${git} -C /root/fixture rev-parse HEAD").strip()
      at = lambda rev: f"path:{source}?rev={rev}"
      revision, _ = drive("revision", [
          {"op": "list", "repository": at(commit), "wildcards": ["checks.x86_64-linux.revision"]},
          {"op": "fingerprint", "repository": at(commit)},
          {"op": "fingerprint", "repository": at("1" * 40)},
          {"op": "shutdown"},
      ])
      probe = revision[0]["items"][0]["drv_path"]
      assert probe.endswith(f"-revision-{commit[:7]}.drv"), f"self.shortRev is lost: {probe}"
      assert revision[1]["fingerprint"] != revision[2]["fingerprint"], f"two commits share one eval cache: {revision}"
      GIT = "${git}"
      DERIVATIONS_FLAKE = "${derivationsFlake}"
      ''
      + import ../../harness/prelude.nix { inherit lib; topology = topo; }
      + builtins.readFile ../standalone/checks.py
      + builtins.readFile ./test.py;
  });
}
