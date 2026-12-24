# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import base64
import json

API = "http://127.0.0.1:8090"
TARGET_ATTRIBUTE_PATHS = {
    "machine": "nixosConfigurations.machine.config.system.build.toplevel",
    "combined": "nixosConfigurations.combined.config.system.build.toplevel",
    "guest": "nixosConfigurations.guest.config.microvm.declaredRunner",
    "second-guest": "nixosConfigurations.second-guest.config.microvm.declaredRunner",
}


def banner(msg):
    print(f"\n=== {msg} ===")


def set_state(node, answers, **state):
    payload = json.dumps({
        "answers": {TARGET_ATTRIBUTE_PATHS[name]: answer for name, answer in answers.items()},
        **state,
    })
    b64 = base64.b64encode(payload.encode()).decode()
    node.succeed(
        f"echo {b64} | base64 -d | curl -sSf -o /dev/null -X POST {API}/control/state --data-binary @-"
    )


def make_run_record(path, build_status, evaluation_status="Building"):
    return {
        "evaluation": "00000000-0000-0000-0000-000000000001",
        "evaluation_status": evaluation_status,
        "commit": "11" * 20,
        "build_status": build_status,
        "store_path": path,
    }


def scripted_attribute_answer(newest, deployable=None, in_progress=False):
    return {"newest": newest, "deployable": deployable, "newer_run_in_progress": in_progress}


def built(path):
    run = make_run_record(path, "Completed")
    return scripted_attribute_answer(run, run)


def start_deploy(node):
    node.succeed("systemctl reset-failed gradient-deploy.service")
    node.succeed("systemctl start --no-block gradient-deploy.service")


def deploy_state(node):
    return node.succeed("systemctl show gradient-deploy.service -p ActiveState --value").strip()


def deploy_log(node):
    invocation = node.succeed(
        "systemctl show gradient-deploy.service -p InvocationID --value"
    ).strip()
    return node.succeed(f"journalctl --no-pager _SYSTEMD_INVOCATION_ID={invocation}")


def await_deploy(node, state="inactive"):
    node.wait_until_succeeds(
        "! systemctl list-jobs --no-legend gradient-deploy.service | grep -q . && "
        "systemctl show gradient-deploy.service -p ActiveState --value | grep -Ex 'inactive|failed'"
    )
    log = deploy_log(node)
    assert deploy_state(node) == state, f"gradient-deploy is not {state}:\n{log}"
    return log


def await_deploy_failure_from_journal(node, *messages):
    log = await_deploy(node, "failed")
    for message in messages:
        assert f"Error: {message}" in log, log
    return log


def await_requests(node, count):
    node.wait_until_succeeds(f"curl -sSf {API}/control/stats | jq -e '.requests >= {count}'")


def current_system(node):
    return node.succeed("readlink /run/current-system").strip()


def microvm_runner(node, name="guest", link="current"):
    return node.succeed(f"readlink -f /var/lib/microvms/{name}/{link}").strip()


def boot(node):
    node.wait_for_unit("gradient-stub-api.service")
    node.wait_until_succeeds(f"curl -sSf {API}/control/stats")
    base = current_system(node)
    deployed = node.succeed("readlink -f /run/current-system/specialisation/deployed").strip()
    assert base != deployed, "specialisation must be a distinct closure"
    return base, deployed


start_all()
BASE_SYSTEM, DEPLOY_SYSTEM = boot(machine)
MICROVM_RUNNERS = json.loads(microvm.succeed("cat /etc/microvm-runners"))
OLD, NEW, NEWER = (MICROVM_RUNNERS[name] for name in ("old", "new", "newer"))

banner("A running newest system ends the run before its build ends")
set_state(machine, {"machine": scripted_attribute_answer(
    make_run_record(BASE_SYSTEM, "Queued"),
    make_run_record(DEPLOY_SYSTEM, "Completed"),
    in_progress=True,
)})
start_deploy(machine)
log = await_deploy(machine)
assert f"system is up to date with {BASE_SYSTEM}" in log, log
assert current_system(machine) == BASE_SYSTEM, "an older build must not replace the newest system"

banner("Only trusted users run gradient-update")
machine.fail("su untrusted -c 'systemctl start --no-ask-password gradient-deploy.service'")
machine.fail("su trusted -c 'systemctl stop --no-ask-password gradient-deploy.service'")
machine.succeed("su trusted -c gradient-update")
await_deploy(machine)

banner("Builds of another branch are never deployed")
set_state(machine, {"machine": built(DEPLOY_SYSTEM)}, branch="feature")
start_deploy(machine)
await_deploy_failure_from_journal(
    machine, "no evaluation of branch main in task wavelens/dotfiles covers"
)
assert current_system(machine) == BASE_SYSTEM, "only the selected branch may switch the system"

banner("A refused API key fails the run without another request")
set_state(machine, {}, status=403)
start_deploy(machine)
await_deploy_failure_from_journal(machine, "the server answered with HTTP status 403")

banner("A failed newest build is reported and changes nothing")
set_state(machine, {"machine": scripted_attribute_answer(
    make_run_record(DEPLOY_SYSTEM, "FailedPermanent", "Failed"),
    make_run_record(BASE_SYSTEM, "Completed"),
)})
start_deploy(machine)
log = await_deploy(machine)
assert f"The newest build {DEPLOY_SYSTEM} of system finished with FailedPermanent" in log, log
assert current_system(machine) == BASE_SYSTEM, "a failed build must not switch the system"

banner("A system no substituter can supply")
unfetchable = "/nix/store/" + "a" * 32 + "-nixos-system-machine"
set_state(machine, {"machine": built(unfetchable)})
start_deploy(machine)
await_deploy_failure_from_journal(
    machine, f"cannot fetch {unfetchable} from a substituter", "not deployed: system"
)
assert current_system(machine) == BASE_SYSTEM, "a failed fetch must not switch the system"

banner("The service waits for a newer build, then deploys it")
set_state(machine, {"machine": scripted_attribute_answer(
    make_run_record(None, None, "EvaluatingFlake"),
    make_run_record(BASE_SYSTEM, "Completed"),
    in_progress=True,
)})
start_deploy(machine)
await_requests(machine, 2)
assert deploy_state(machine) == "activating", "must wait while the newest commit is evaluated"
set_state(machine, {}, status=503)
await_requests(machine, 2)
assert deploy_state(machine) == "activating", "must survive a restart of the server"
set_state(machine, {"machine": built(DEPLOY_SYSTEM)})
log = await_deploy(machine)
assert f"Deployment of {DEPLOY_SYSTEM} to system completed successfully" in log, log
machine.succeed("test -e /etc/gradient-deployed")
assert current_system(machine) == DEPLOY_SYSTEM, current_system(machine)

banner("An incomplete activation of the current system runs again")
machine.succeed("touch /var/lib/gradient-deploy/activation-incomplete")
start_deploy(machine)
log = await_deploy(machine)
assert f"Deployment of {DEPLOY_SYSTEM} to system completed successfully" in log, log
machine.succeed("test ! -e /var/lib/gradient-deploy/activation-incomplete")

banner("An undeployed MicroVM is skipped while the other MicroVMs deploy")
microvm.wait_for_unit("gradient-stub-api.service")
microvm.wait_until_succeeds(f"curl -sSf {API}/control/stats")
microvm.succeed(
    "mv /var/lib/microvms/second-guest /var/lib/microvms/second-guest.not-deployed"
)
set_state(microvm, {"guest": built(OLD), "second-guest": built(NEWER)})
start_deploy(microvm)
log = await_deploy_failure_from_journal(
    microvm, "microvm second-guest has no state directory", "not deployed: microvm second-guest"
)
assert f"Deployment of {OLD} to microvm guest completed successfully" in log, log
microvm.succeed("test ! -e /var/lib/microvms/second-guest")
microvm.succeed(
    "mv /var/lib/microvms/second-guest.not-deployed /var/lib/microvms/second-guest"
)
assert microvm_runner(microvm, "second-guest") == OLD

banner("MicroVM deployment installs each selected runner and restarts its MicroVM")
microvm.succeed("systemctl start microvm@second-guest.service")
set_state(microvm, {"guest": built(NEW), "second-guest": built(NEWER)})
start_deploy(microvm)
await_deploy(microvm)
for name, runner in [("guest", NEW), ("second-guest", NEWER)]:
    assert microvm_runner(microvm, name) == runner
    assert microvm_runner(microvm, name, "booted") == runner
    microvm.succeed(f"systemctl is-active microvm@{name}.service")
    microvm.succeed(f'test "$(readlink -f /nix/var/nix/gcroots/microvm/{name})" = {runner}')
    microvm.succeed(f'test "$(readlink -f /nix/var/nix/gcroots/microvm/old-{name})" = {OLD}')

banner("Running MicroVM runners end the run")
runs = microvm.succeed("wc -l < /run/microvm-runs")
start_deploy(microvm)
log = await_deploy(microvm)
assert f"microvm guest is up to date with {NEW}" in log, log
assert microvm.succeed("wc -l < /run/microvm-runs") == runs, "must not restart a running MicroVM"

banner("A MicroVM runner no substituter can supply")
unfetchable_runner = "/nix/store/" + "a" * 32 + "-microvm-runner-unfetchable"
set_state(microvm, {"guest": built(unfetchable_runner), "second-guest": built(NEWER)})
start_deploy(microvm)
log = await_deploy_failure_from_journal(
    microvm, f"cannot fetch {unfetchable_runner} from a substituter", "not deployed: microvm guest"
)
assert log.count("Retrying in 1s") == 3, log
assert microvm_runner(microvm) == NEW
assert microvm_runner(microvm, link="booted") == NEW

banner("A non-runner output cannot be activated as a MicroVM")
invalid = MICROVM_RUNNERS["invalid"]
set_state(microvm, {"guest": built(invalid), "second-guest": built(NEWER)})
start_deploy(microvm)
log = await_deploy_failure_from_journal(
    microvm, f"MicroVM runner {invalid} has no executable bin/microvm-run"
)
assert "Retrying" not in log, log
assert microvm_runner(microvm) == NEW

banner("A MicroVM of the host configuration is never replaced")
microvm.succeed("touch /var/lib/microvms/second-guest/toplevel")
set_state(microvm, {"guest": built(NEW), "second-guest": built(OLD)})
start_deploy(microvm)
await_deploy_failure_from_journal(microvm, "microvm second-guest belongs to the host configuration")
assert microvm_runner(microvm, "second-guest") == NEWER
microvm.succeed("rm /var/lib/microvms/second-guest/toplevel")

banner("A restart failure is retried and keeps the last working runner")
microvm.succeed("touch /run/fail-microvm-restart-once")
set_state(microvm, {"guest": built(NEWER), "second-guest": built(NEWER)})
start_deploy(microvm)
log = await_deploy(microvm)
assert log.count("Retrying in 1s") == 1, log
assert microvm_runner(microvm, link="booted") == NEWER
assert microvm_runner(microvm, link="old") == NEW

banner("A MicroVM that never restarts leaves its last working runner as old")
microvm.succeed("touch /run/fail-microvm-restart")
set_state(microvm, {"guest": built(OLD), "second-guest": built(NEWER)})
start_deploy(microvm)
await_deploy_failure_from_journal(microvm, "restarting MicroVM guest failed")
assert microvm_runner(microvm, link="old") == NEWER
microvm.succeed("rm /run/fail-microvm-restart")
start_deploy(microvm)
await_deploy(microvm)
assert microvm_runner(microvm, link="booted") == OLD
assert microvm_runner(microvm, link="old") == NEWER

banner("A failed host system does not block the MicroVMs")
COMBINED_BASE, COMBINED_DEPLOYED = boot(combined)
set_state(combined, {
    "combined": built(unfetchable), "guest": built(NEW), "second-guest": built(NEWER),
})
start_deploy(combined)
await_deploy_failure_from_journal(combined, "not deployed: system")
assert current_system(combined) == COMBINED_BASE
assert microvm_runner(combined) == NEW

banner("One run deploys the host system and its MicroVMs")
set_state(combined, {
    "combined": built(COMBINED_DEPLOYED), "guest": built(NEWER), "second-guest": built(NEWER),
})
start_deploy(combined)
await_deploy(combined)
assert current_system(combined) == COMBINED_DEPLOYED
assert microvm_runner(combined) == NEWER
