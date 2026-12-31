# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import shlex

API = "http://127.0.0.1:3000/api/v1"
MAIN = "/var/lib/git/main/program"
FORK = "/var/lib/git/external/program"
SAVED = "/var/cache/gradient-worker/saved"
LEFTOVER = "/var/cache/gradient-worker/leftover"
RETRY_LINE = "the build with the compile cache failed, building again without the cache"
CHECK_LINE = "running the check"
ENDED = {"Completed", "Failed", "Aborted"}


def curl(method, path, body=None, headers=()):
    parts = ["curl", "-sS", "-X", method, f"{API}/{path}"]
    for header in headers:
        parts += ["-H", header]
    if body is not None:
        parts += ["-H", "Content-Type: application/json", "-d", body]
    return machine.succeed(shlex.join(parts))


def api(method, path, body=None):
    headers = [f"Authorization: Bearer {token}"] if token else []
    reply = json.loads(curl(method, path, body and json.dumps(body), headers))
    assert reply.get("error") is False, f"{method} {path}: {reply.get('message')}"
    return reply["message"]


def commit_changed_files(repository, files):
    for name, text in files.items():
        machine.succeed(f"printf %s {shlex.quote(text)} > {repository}/{name}")
    machine.succeed(f"git -C {repository} add -A && git -C {repository} commit -qm change")
    return machine.succeed(f"git -C {repository} rev-parse HEAD").strip()


def start_evaluation():
    return api("POST", "tasks/project/program/evaluate")["id"]


def wait_for_evaluation_build_and_log(evaluation, expected):
    last = {}

    def has_ended(_):
        last.update(api("GET", f"evals/{evaluation}"))
        return last["status"] in ENDED

    with machine.nested(f"waiting for evaluation {evaluation}"):
        retry(has_ended, timeout_seconds=180)
    builds = api("GET", f"evals/{evaluation}/builds")["builds"]
    logs = [
        curl("GET", f"builds/{build['id']}/log", headers=[f"Authorization: Bearer {token}", "Accept: text/plain"])
        for build in builds
    ]
    print(f"{last}\n{builds}\n" + "\n".join(logs))
    assert last["status"] == expected, last["status"]
    assert len(builds) == 1, builds
    return builds[0], logs[0]


def run_evaluation(expected="Completed"):
    return wait_for_evaluation_build_and_log(start_evaluation(), expected)


def saved_folders():
    return machine.succeed(f"ls {SAVED}").split()


def saved_compiler_files_listing():
    return machine.succeed(f"cd {SAVED} && find . -type f -printf '%P %s %T@\\n' | sort")


def delete_leftover_files():
    machine.succeed("systemctl start gradient-worker-remove-leftover-files.service")
    assert machine.succeed(f"ls -A {LEFTOVER}") == "", "files are left"


def program_output(build):
    path = api("GET", f"builds/{build['id']}")["output"]["out"]
    return machine.succeed(f"/nix/store/{path}/bin/program").strip()


start_all()
token = None
machine.wait_for_unit("git-daemon.service")
machine.succeed(
    f"mkdir -p {MAIN} && cp -r --no-preserve=mode {TEST_REPOSITORY}/. {MAIN} && git -C {MAIN} init -qb main"
)
commit_changed_files(MAIN, {})
machine.succeed(f"mkdir -p {FORK} && git clone -q {MAIN} {FORK}")
machine.wait_for_unit("gradient-server.service")
machine.wait_for_open_port(3000)
token = api("POST", "auth/basic/login", {"loginname": "admin", "password": "admin_password"})
with machine.nested("waiting for the worker to connect"):
    retry(lambda _: any(worker.get("live") for worker in api("GET", "projects/project/workers")), timeout_seconds=60)

with subtest("The first build passes and its compiler files are saved"):
    build, log = run_evaluation()
    assert not build["used_compile_cache"], build
    assert "Compiling library" in log and RETRY_LINE not in log
    assert len(saved_folders()) == 1, saved_folders()

with subtest("A changed file compiles only its own crate"):
    main_file = machine.succeed(f"cat {MAIN}/package/program/src/main.rs")
    commit_changed_files(MAIN, {"package/program/src/main.rs": main_file + "// changed\n"})
    build, log = run_evaluation()
    assert build["used_compile_cache"], build
    assert "Compiling program" in log and "Compiling library" not in log

with subtest("A build that fails only with saved files passes without them"):
    check = machine.succeed(f"cat {MAIN}/package/check.sh")
    commit_changed_files(MAIN, {"package/check.sh": check + "test ! -e /gradient-cache/target\n"})
    build, log = run_evaluation()
    assert not build["used_compile_cache"], build
    assert RETRY_LINE in log and log.count(CHECK_LINE) == 2
    assert saved_folders() == [], saved_folders()

with subtest("A real failure fails after both tries"):
    commit_changed_files(MAIN, {"package/check.sh": check + "false\n"})
    build, log = run_evaluation("Failed")
    assert build["status"] == "FailedPermanent", build
    assert RETRY_LINE in log and log.count(CHECK_LINE) == 2

with subtest("A failure before the cache is used fails after one try"):
    flake = machine.succeed(f"cat {MAIN}/flake.nix")
    early_failure = 'preConfigure = "echo running the check; exit 1";\n      installPhase'
    commit_changed_files(MAIN, {"flake.nix": flake.replace("installPhase", early_failure)})
    build, log = run_evaluation("Failed")
    assert build["status"] == "FailedPermanent", build
    assert RETRY_LINE not in log and log.count(CHECK_LINE) == 1
    commit_changed_files(MAIN, {"flake.nix": flake})

with subtest("A pull request from a fork reads the saved files of main and saves nothing"):
    base = commit_changed_files(MAIN, {"package/check.sh": check + "true\n"})
    run_evaluation()
    before = saved_compiler_files_listing()
    assert before
    machine.succeed(f"git -C {FORK} pull -q origin main && git -C {FORK} checkout -qb feature")
    head = commit_changed_files(FORK, {"package/program/src/main.rs": main_file + "// from a fork\n"})
    payload = json.dumps({
        "action": "opened",
        "pull_request": {
            "number": 7,
            "title": "change",
            "user": {"login": "contributor"},
            "head": {
                "sha": head,
                "ref": "feature",
                "repo": {"full_name": "external/program", "clone_url": "git://localhost/external/program"},
            },
            "base": {"sha": base, "ref": "main"},
        },
        "repository": {"full_name": "main/program", "clone_url": "git://localhost/main/program"},
        "sender": {"login": "contributor"},
    })
    signature = machine.succeed(
        f"printf %s {shlex.quote(payload)} | openssl dgst -sha256 -hmac {WEBHOOK_SECRET} -r | cut -d' ' -f1"
    ).strip()
    reply = curl("POST", "hooks/gitea/project/git-host", payload, [
        "X-Gitea-Event: pull_request", f"X-Gitea-Signature: {signature}"])
    print(reply)
    queued = json.loads(reply)["message"]["queued"]
    build, log = wait_for_evaluation_build_and_log(queued[0]["evaluation_id"], "Completed")
    assert build["used_compile_cache"], build
    assert "Compiling program" in log and "Compiling library" not in log
    assert saved_compiler_files_listing() == before

with subtest("Files of an aborted build are deleted by the timer's service"):
    commit_changed_files(MAIN, {"package/check.sh": check + "sleep 98765\n"})
    evaluation = start_evaluation()
    machine.wait_until_succeeds("pgrep -xf 'sleep 98765'", timeout=300)
    delete_leftover_files()
    api("POST", f"evals/{evaluation}", {"method": "abort"})
    machine.wait_until_succeeds(f"find {LEFTOVER} -mindepth 1 | grep -q .", timeout=60)
    delete_leftover_files()
    assert saved_compiler_files_listing() == before

with subtest("A new version without other changes is in the program"):
    commit_changed_files(MAIN, {"package/check.sh": check + "true\n"})
    commit_changed_files(MAIN, {"flake.nix": flake.replace('version = "1.0"', 'version = "2.0"')})
    build, log = run_evaluation()
    assert build["used_compile_cache"], build
    assert "Compiling library" not in log
    assert program_output(build) == "hello 2.0"
