# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

BASE = "http://localhost"
API_KEY_FILE = "/root/project-api-key"


def create_project_api_key_file(token):
    key = api(machine, BASE, "POST", "projects/personal/api-keys", token, {
        "name": "grpc-store",
        "projects": [{"project": "personal", "permissions": ["viewProject", "triggerEvaluation"]}],
    })
    machine.succeed(f"umask 077 && printf %s {shlex.quote(key)} > {API_KEY_FILE}")


start_all()
machine.wait_for_unit("gradient-standalone-login.service")
assert_serving(machine, BASE)
token = login(machine, BASE, machine.succeed("cat /var/lib/gradient-standalone/admin-password").strip())

api(machine, BASE, "PUT", "projects", token,
    {"name": "personal", "display_name": "Personal", "description": "grpc"})
api(machine, BASE, "PUT", "caches", token,
    {"name": "main", "display_name": "Main", "description": "grpc", "priority": 10})
for upstream in api(machine, BASE, "GET", "caches/main/upstream-caches", token):
    api(machine, BASE, "DELETE", f"caches/main/upstream-caches/{upstream['id']}", token)
api(machine, BASE, "POST", "projects/personal/subscribe/main", token)
create_project_api_key_file(token)

quoted_grpc_store_url = shlex.quote(
    f"grpc://localhost:443?token-file={API_KEY_FILE}&ca-cert={CA_CERTIFICATE}")
nix = f"{NIX_WITH_GRPC_STORE} --extra-experimental-features nix-command"

with subtest("A derivation with input derivations builds over gRPC"):
    status, output = machine.execute(
        f"timeout 300 {nix} build --no-link --print-out-paths --eval-store auto "
        f"--store {quoted_grpc_store_url} -f {DERIVATION_GRAPH} 2>/tmp/build.log")
    assert status == 0, machine.succeed("cat /tmp/build.log")
    top = output.strip()
    assert top.endswith("-grpc-top"), output
    machine.succeed(f"{nix} path-info --store {quoted_grpc_store_url} {top}")

with subtest("The builds belong to the build request task"):
    evaluations = api(machine, BASE, "GET", "tasks/personal/build-request/evaluations?limit=100", token)
    builds = [build for evaluation in evaluations
              for build in api(machine, BASE, "GET", f"evals/{evaluation['id']}/builds", token)["builds"]]
    built = {name for build in builds if build["status"] == "Completed"
             for name in ["base", "left", "right", "top"] if f"grpc-{name}" in build["name"]}
    assert built == {"base", "left", "right", "top"}, builds

with subtest("A check build fails without retries"):
    status, _ = machine.execute(
        f"timeout 120 {nix} build --rebuild --no-link --eval-store auto "
        f"--store {quoted_grpc_store_url} -f {DERIVATION_GRAPH} 2>/tmp/check.log")
    check_log = machine.succeed("cat /tmp/check.log")
    assert status not in (0, 124), check_log
    assert "Gradient can't check or repair a build" in check_log, check_log
    assert "asking the scheduler again" not in check_log, check_log
