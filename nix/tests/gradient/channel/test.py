# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import json
import shlex

API = "http://gradient.local/api/v1"
PROJECT = "nix-channels-project-name"
TASK = "publish-nix-channel"
CHANNEL = f"http://gradient.local/channel/{PROJECT}/{TASK}"
CONSUMER = "/root/channel-consumer"
REPOSITORY = "/var/lib/git/channel-repo"


def banner(msg):
    print(f"\n=== {msg} ===")


def api(method, path, token=None, body=None):
    cmd = f"curl -sS -X {method} {API}/{path}"
    if token:
        cmd += f" -H 'Authorization: Bearer {token}'"
    if body is not None:
        cmd += f" -H 'Content-Type: application/json' -d {shlex.quote(json.dumps(body))}"
    j = json.loads(machine.succeed(cmd))
    assert j.get("error") is False, f"{method} {path}: {j.get('message')}"
    return j.get("message")


def sql(query):
    return machine.succeed(f"runuser -u postgres -- psql -d gradient -At -c {shlex.quote(query)}").strip()


def write(path, text):
    machine.succeed(f"mkdir -p $(dirname {path}) && printf '%s' {shlex.quote(text)} > {path}")


def evaluations():
    rows = sql(
        "SELECT e.id || ' ' || e.status::text || ' ' || e.flake_generated::text || ' ' || (e.trigger IS NOT NULL)::text"
        " || ' ' || encode(c.hash, 'hex')"
        f" FROM evaluation e JOIN task t ON t.id = e.task JOIN commit c ON c.id = e.commit WHERE t.name = '{TASK}' ORDER BY e.created_at"
    )
    return [dict(zip(["id", "status", "flake_generated", "triggered", "commit"], r.split())) for r in rows.splitlines()]


def wait_for_completed_evaluation(count):
    def completed(_):
        evals = evaluations()
        print(evals)
        for e in evals:
            if e["status"] == "4":
                print(sql(f"SELECT waiting_reason FROM evaluation WHERE id = '{e['id']}'"))
            if e["status"] in ("6", "7"):
                messages = sql(f"SELECT message FROM evaluation_message WHERE evaluation = '{e['id']}'")
                raise Exception(f"evaluation {e['id']} ended in status {e['status']}: {messages}")
        return len(evals) >= count and evals[count - 1]["status"] == "5"

    with machine.nested(f"waiting for evaluation {count} to complete"):
        retry(completed, timeout_seconds=600)
    return evaluations()[count - 1]


def pins(evaluation):
    return sql(f"SELECT name || ' ' || url || ' ' || locked_url FROM evaluation_channel_pin WHERE evaluation = '{evaluation}'")


start_all()
machine.wait_for_unit("gradient-server.service")
machine.wait_for_open_port(3000)
machine.wait_for_unit("nginx.service")
machine.wait_for_unit("git-daemon.service")
machine.wait_for_open_port(8080)

banner("The upstream channel answers with an immutable link")
headers = machine.succeed("curl -sS -o /dev/null -D - http://testHostName:8080/nixexprs.tar.xz")
assert 'rel="immutable"' in headers and "nixpkgs-1.tar.xz" in headers, headers

banner("A repository without flake.nix looks up <nixpkgs>")
machine.succeed("git config --global init.defaultBranch main")
machine.succeed("git config --global user.email t@t && git config --global user.name t")
write(f"{REPOSITORY}/default.nix", "let pkgs = import <nixpkgs> { }; in { hello = pkgs.hello; }\n")
write(f"{REPOSITORY}/tarball_content.txt", "published by gradient")
machine.succeed(f"git -C {REPOSITORY} init -q && git -C {REPOSITORY} add . && git -C {REPOSITORY} commit -qm init")
machine.succeed(f"chown -R git:git {REPOSITORY}")
commit = machine.succeed(f"git -C {REPOSITORY} rev-parse HEAD").strip()

banner("Project with Nix channels, a cache and the local worker")
token = api("POST", "auth/basic/login", body={"loginname": "admin", "password": "admin_password"})
machine.succeed("gradient config Server http://gradient.local")
machine.succeed(f"gradient config AuthToken {token}")
machine.succeed(f"gradient project create --name {PROJECT} --display-name Channels --description d")
machine.succeed(f"gradient project select {PROJECT}")
machine.fail("gradient project channel add nixpkgs http://testHostName:8080")
machine.succeed("gradient project edit --enable-nix-channels true")
machine.succeed("gradient project channel add nixpkgs http://testHostName:8080")
assert "nixpkgs" in machine.succeed("gradient project channel list")

api("PUT", "caches", token=token, body={
    "name": "build-output-cache", "display_name": "Cache", "description": "d", "priority": 10})
for upstream in api("GET", "caches/build-output-cache/upstream-caches", token=token):
    api("DELETE", f"caches/build-output-cache/upstream-caches/{upstream['id']}", token=token)
api("POST", f"projects/{PROJECT}/subscribe/build-output-cache", token=token)
api("POST", f"projects/{PROJECT}/teams", token=token, body={"team": "server", "users": False, "workers": True})
machine.systemctl("restart gradient-worker.service")


def worker_is_live(_):
    workers = api("GET", f"projects/{PROJECT}/workers", token=token)
    return any(w.get("team") == "server" and w.get("live") is not None for w in workers)


with machine.nested("waiting for the worker to connect"):
    retry(worker_is_live, timeout_seconds=120)

banner("Channel task with a Nix channel polling trigger")
machine.succeed(
    f"gradient task create --name {TASK} --display-name Publish --description d"
    " --repository git://testHostName/channel-repo --wildcard 'legacyPackages.x86_64-linux.*'"
    " --kind channel --channel-branch main --branch main --trigger nix-channel=10"
)
machine.succeed(f"gradient task select {TASK}")
machine.succeed("gradient task evaluate")

banner("The generated flake builds and the pin is stored")
first = wait_for_completed_evaluation(1)
assert first["flake_generated"] == "true", first
pinned = pins(first["id"]).lower()
assert pinned.startswith("nixpkgs http://testhostname:8080") and pinned.endswith("/nixpkgs-1.tar.xz"), pinned
built = sql(f"SELECT count(*) FROM build_job WHERE evaluation = '{first['id']}'")
assert built != "0", "the evaluation built nothing"

banner("The channel advances to the evaluated commit")
view_only_api_key = api("POST", "user/keys", token=token, body={
    "name": "api_key_name", "projects": [{"project": PROJECT, "permissions": ["viewProject"]}]})
assert view_only_api_key.startswith("GRAD"), view_only_api_key
machine.succeed(f"printf 'machine gradient.local login gradient password %s\\n' {view_only_api_key} > /root/netrc")
NETRC = "NIX_CONFIG='netrc-file = /root/netrc'"
assert machine.succeed(f"curl -s -o /dev/null -w '%{{http_code}}' {CHANNEL}/nixexprs.tar.xz") == "401"
with machine.nested("waiting for the channel to advance"):
    retry(lambda _: machine.succeed(f"curl -s --netrc-file /root/netrc {CHANNEL}/git-revision") == commit, timeout_seconds=300)

channel = api("GET", f"tasks/{PROJECT}/{TASK}/channel", token=token)
assert channel["current_update"]["commit"] == commit, channel
assert channel["current_update"]["has_default_nix"], channel
redirect = machine.succeed(f"curl -sS --netrc-file /root/netrc -o /dev/null -D - {CHANNEL}/nixexprs.tar.xz")
assert "302" in redirect.splitlines()[0] and 'rel="immutable"' in redirect, redirect

banner("nix-channel reads the published channel")
machine.succeed("HOME=/root nix-channel --remove nixos")
machine.succeed(f"HOME=/root {NETRC} nix-channel --add {CHANNEL} published_channel_name")
machine.succeed(f"HOME=/root {NETRC} nix-channel --update published_channel_name")
content = json.loads(machine.succeed(
    "nix-instantiate --eval --json -I /root/.nix-defexpr/channels"
    " -E 'builtins.readFile <published_channel_name/tarball_content.txt>'"
))
assert content == "published by gradient", content

banner("A flake tarball input reads the published channel")
write(f"{CONSUMER}/flake.nix", f"""{{
  inputs.published_channel_name = {{ url = "{CHANNEL}/nixexprs.tar.xz"; flake = false; }};
  outputs = {{ self, published_channel_name }}: {{
    content = builtins.readFile "${{published_channel_name}}/tarball_content.txt";
  }};
}}
""")
machine.succeed(f"{NETRC} nix flake lock path:{CONSUMER}")
content = machine.succeed(f"{NETRC} nix eval --raw path:{CONSUMER}#content")
assert content == "published by gradient", content
lock = json.loads(machine.succeed(f"cat {CONSUMER}/flake.lock"))
locked = lock["nodes"]["published_channel_name"]["locked"]["url"]
assert f"/channel/{PROJECT}/{TASK}/updates/" in locked, locked

banner("A newer upstream tarball starts an evaluation through the trigger")
with machine.nested("waiting for the trigger to record the first tarball"):
    retry(lambda _: sql("SELECT count(*) FROM channel_trigger_version") == "1", timeout_seconds=120)
machine.succeed("echo 2 > /var/lib/upstream-channel/current")
second = wait_for_completed_evaluation(2)
assert second["triggered"] == "true", second
assert second["commit"] == first["commit"] == commit, (first, second)
pinned = pins(second["id"]).lower()
assert pinned.endswith("/nixpkgs-2.tar.xz"), pinned

banner("Channel test PASSED")
