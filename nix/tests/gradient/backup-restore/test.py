# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

# The node configuration and restore command follow the guide
# `docs/src/guides/back-up-and-restore.md`. Change both together.

from datetime import timedelta
import json

SERVER = "http://127.0.0.1:3000"
API = f"{SERVER}/api/v1"
SECRETS = "/var/lib/gradient-secrets"
KEY_COPY = "/root/gradient-secrets-copy"
DUMP = "/var/backup/postgresql/gradient.sql.zstd"


def banner(msg):
    print(f"\n=== {msg} ===")


def api(method, path, token=None, body=None):
    cmd = f"curl -sS -X {method} {API}/{path}"
    if token:
        cmd += f" -H 'Authorization: Bearer {token}'"
    if body is not None:
        cmd += f" -H 'Content-Type: application/json' -d '{json.dumps(body)}'"
    j = json.loads(machine.succeed(cmd))
    assert j.get("error") is False, f"{method} {path}: {j.get('message')}"
    return j.get("message")


def status(path, token):
    return machine.succeed(
        f"curl -s -o /dev/null -w '%{{http_code}}' -H 'Authorization: Bearer {token}' {API}/{path}"
    ).strip()


def wait_for_server():
    machine.wait_for_unit("gradient-server.service")
    machine.wait_for_open_port(3000)
    return api("POST", "auth/basic/login", body={"loginname": "admin", "password": "admin_password"})


def create_cache(name, token):
    api("PUT", "caches", token=token, body={
        "name": name, "display_name": name, "description": "d", "priority": 10, "public": True})


start_all()
admin = wait_for_server()

banner("Data before the backup")
create_cache("main", admin)
public_key_before_backup = api("GET", "caches/main/public-key", token=admin)
crypt_checksum_before_backup = machine.succeed(f"sha256sum {SECRETS}/crypt")

machine.succeed(f"gradient config Server {SERVER}")
machine.succeed(f"gradient config AuthToken {admin}")
machine.succeed("echo backup-restore > /tmp/uploaded-file")
uploaded_file_store_path = machine.succeed("nix-store --add /tmp/uploaded-file").strip()
store_path_hash = uploaded_file_store_path.removeprefix("/nix/store/").split("-")[0]
machine.succeed(f"gradient cache upload main {uploaded_file_store_path}")

narinfo_url = f"{SERVER}/cache/main/{store_path_hash}.narinfo"
machine.wait_until_succeeds(f"curl -sf {narinfo_url} | grep -q '^Sig:'", timeout=timedelta(seconds=60))
narinfo_text_before_backup = machine.succeed(f"curl -sf {narinfo_url}")
nar_url = next(
    line.removeprefix("URL: ") for line in narinfo_text_before_backup.splitlines() if line.startswith("URL: "))

banner("Backup while the server is active")
machine.succeed("systemctl start restic-backups-gradient.service")
machine.succeed(f"test -s {DUMP}")
machine.succeed(f"cp -a {SECRETS} {KEY_COPY}")
create_cache("cache-after-backup", admin)

banner("Loss of the host: empty database, empty state directory, new secrets")
machine.succeed("systemctl stop gradient-server.service")
machine.succeed("sudo -u postgres dropdb gradient")
machine.succeed(f"rm -rf /var/lib/gradient/* /var/backup/postgresql/* {SECRETS}/*")
machine.succeed("sudo -u postgres createdb -O gradient gradient")
machine.succeed("/run/current-system/activate")
machine.succeed("systemctl start gradient-server.service")
admin = wait_for_server()
assert status("caches/main/public-key", admin) == "404"

banner("Restore with the commands of the guide")
machine.succeed("systemctl stop gradient-server.service")
machine.succeed(f"cp -a {KEY_COPY}/. {SECRETS}/")
machine.succeed("restic-gradient restore latest --target /")
machine.succeed("chown -R gradient:gradient /var/lib/gradient")
machine.succeed("sudo -u postgres dropdb --if-exists gradient")
machine.succeed(f"zstd -dc {DUMP} | sudo -u postgres psql --set ON_ERROR_STOP=1 postgres")
machine.succeed("systemctl start gradient-server.service")
admin = wait_for_server()

banner("Restored instance")
assert machine.succeed(f"sha256sum {SECRETS}/crypt") == crypt_checksum_before_backup
assert api("GET", "caches/main/public-key", token=admin) == public_key_before_backup
assert status("caches/cache-after-backup/public-key", admin) == "404"
assert machine.succeed(f"curl -sf {narinfo_url}") == narinfo_text_before_backup
machine.succeed(f"curl -sf {SERVER}/cache/main/{nar_url} -o /tmp/restored.nar.zst")
machine.succeed("test -s /tmp/restored.nar.zst")
