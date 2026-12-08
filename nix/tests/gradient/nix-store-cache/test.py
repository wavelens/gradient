# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

BASE = "http://server"
NIX = "nix --extra-experimental-features nix-command"


def banner(msg):
    print(f"\n=== {msg} ===")


def store_path_hash(store_path):
    return store_path.removeprefix("/nix/store/").split("-")[0]


def gcroot_path(store_path):
    base = store_path.removeprefix("/nix/store/")
    return f"{GCROOTS}/{base[:2]}/{base}"


def is_store_path_valid(node, store_path):
    return node.execute(f"nix-store --check-validity {store_path}")[0] == 0


banner("The upstream serves a signed path that no worker uploads")
start_all()
upstream.wait_for_unit("nginx.service")
upstream.succeed(f"{NIX} copy --to 'file:///srv/cache?secret-key=/etc/upstream-key' {UPSTREAM_ONLY}")
upstream.succeed("chmod -R a+rX /srv/cache")
server.wait_until_succeeds(f"curl -sf http://upstream/{store_path_hash(UPSTREAM_ONLY)}.narinfo")

server.wait_for_unit("git-daemon.service")
server.succeed(
    f"{GIT} init -b main /var/lib/git/app "
    "&& cp /srv/flake.nix /srv/test-derivations.nix /var/lib/git/app/ "
    f"&& {GIT} -C /var/lib/git/app add flake.nix test-derivations.nix "
    f"&& {GIT} -C /var/lib/git/app -c user.name=t -c user.email=t@t commit -m init "
    "&& chown -R git:git /var/lib/git/app"
)

server.wait_for_unit("gradient-server.service")
server.wait_for_open_port(3000)
wait_workers_ready()
token = login(server, BASE, "admin_password")

banner("The worker builds the chain and uploads it")
eval_id = api(server, BASE, "POST", "tasks/project/app/evaluate", token)["id"]
wait_for_green_evaluation(server, BASE, token, eval_id)


def nars_imported_and_gcroots_exist(_):
    storage = api(server, BASE, "GET", "admin/storage", token)
    assert storage["backend"] == "nix-store", storage
    status = storage["nix_store"]
    print(f"nar imports: {status}")
    roots = all(server.execute(f"test -L {gcroot_path(p)}")[0] == 0 for p in [DEPENDENCY, DEPENDENT])
    return roots and status["waiting"] == 0 and status["blocked"] == 0


with server.nested("waiting for the nar imports"):
    retry(nars_imported_and_gcroots_exist, timeout_seconds=300)

upload_finished_path_hashes = server.succeed(
    "runuser -u postgres -- psql -d gradient -At -c 'SELECT hash FROM cached_path ORDER BY created_at'"
).split()
assert upload_finished_path_hashes.index(store_path_hash(DEPENDENT)) < upload_finished_path_hashes.index(
    store_path_hash(DEPENDENCY)
), f"the dependency arrived before its dependent: {upload_finished_path_hashes}"

banner("Root symlinks keep the uploaded paths")
for path in [DEPENDENCY, DEPENDENT]:
    assert server.succeed(f"readlink {gcroot_path(path)}").strip() == path, path
assert is_store_path_valid(server, UPSTREAM_ONLY), "the server did not fetch the upstream-only reference"
server.fail(f"test -e {gcroot_path(UPSTREAM_ONLY)}")

banner("Garbage collection right after the upload keeps every path")
server.succeed("nix-collect-garbage -d")
for path in [DEPENDENCY, DEPENDENT, UPSTREAM_ONLY]:
    assert is_store_path_valid(server, path), f"garbage collection deleted {path}"

banner("A client copies the dependency from the cache")
public_key = api(server, BASE, "GET", "caches/main/public-key", token)
for path in [DEPENDENCY, DEPENDENT]:
    narinfo = client.succeed(f"curl -sf {BASE}/cache/main/{store_path_hash(path)}.narinfo")
    assert "Compression: zstd" in narinfo, narinfo
    assert "FileHash" not in narinfo, narinfo
client.succeed(
    f"{NIX} copy --option trusted-public-keys '{public_key}' --from {BASE}/cache/main {DEPENDENCY}"
)
assert is_store_path_valid(client, DEPENDENCY)

banner("Deleting the cache entries releases the paths")
# Deletions of cache entries put the build of chain back in the queue. A running worker can upload chain again. The server can fetch upstream-only from an upstream cache again during garbage collection.
worker.succeed("systemctl stop gradient-worker.service")
for path in [DEPENDENT, DEPENDENCY]:
    server.succeed(
        f"curl -sf -X DELETE -H 'Authorization: Bearer {token}' "
        f"{BASE}/api/v1/caches/main/nars/{store_path_hash(path)}"
    )
for path in [DEPENDENT, DEPENDENCY]:
    server.wait_until_fails(f"test -e {gcroot_path(path)}", timeout=120)
server.succeed("nix-collect-garbage -d")
for path in [DEPENDENCY, DEPENDENT, UPSTREAM_ONLY]:
    assert not is_store_path_valid(server, path), f"garbage collection kept {path}"

banner("An S3 bucket on the nix-store backend stops the server")
since = server.succeed("date +%s").strip()
server.succeed(
    "mkdir -p /run/systemd/system/gradient-server.service.d "
    "&& printf '[Service]\\nEnvironment=GRADIENT_S3_BUCKET=gradient\\n' "
    "> /run/systemd/system/gradient-server.service.d/s3-bucket.conf "
    "&& systemctl daemon-reload"
)
server.fail("systemctl restart gradient-server.service")
server.wait_until_succeeds(
    f"journalctl -u gradient-server.service --no-pager --since @{since} | grep -F storage.backend"
)
