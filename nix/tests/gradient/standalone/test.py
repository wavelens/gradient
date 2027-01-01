# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

BASE = "http://localhost"

start_all()
machine.wait_for_unit("git-daemon.service")
machine.succeed(
    "git init -b main /srv/git/personal && cp /srv/flake.nix /srv/git/personal/ "
    "&& git -C /srv/git/personal add flake.nix "
    "&& git -C /srv/git/personal -c user.name=t -c user.email=t@t commit -m init "
    "&& chown -R git:git /srv/git/personal"
)

machine.wait_for_unit("gradient-standalone-login.service")
assert_serving(machine, BASE)

password = machine.succeed("cat /var/lib/gradient-standalone/admin-password").strip()
machine.succeed(f"journalctl -u gradient-standalone-login.service | grep -F 'admin / {password}'")
token = login(machine, BASE, password)

eval_id = create_personal_project(machine, BASE, token, "git://localhost/personal")
wait_for_green_evaluation(machine, BASE, token, eval_id)
assert_imported_derivation_built(machine, BASE, token, eval_id)
assert_git_package_built_and_cached(machine, BASE, token, eval_id)

repeated_eval_id = start_next_evaluation(machine, BASE, token)
assert repeated_eval_id != eval_id
wait_for_green_evaluation(machine, BASE, token, repeated_eval_id)
assert_imported_derivation_built(machine, BASE, token, repeated_eval_id)


def verify_git_cache_upload():
    machine.succeed(f"gradient config Server {BASE} && gradient config AuthToken {token}")
    nix = "nix --extra-experimental-features 'nix-command git-hashing'"
    store_path = machine.succeed(
        "mkdir -p /tmp/source/empty && echo uploaded > /tmp/source/file "
        f"&& {nix} store add --mode git --hash-algo sha1 /tmp/source"
    ).strip()
    machine.succeed(f"gradient cache upload main {store_path}")
    store_hash = store_path.removeprefix("/nix/store/").split("-")[0]
    machine.wait_until_succeeds(
        f"curl -sf -u ':{token}' {BASE}/cache/main/{store_hash}.narinfo "
        f"| grep -xF 'StorePath: {store_path}'",
        timeout=timedelta(seconds=120))


verify_git_cache_upload()

machine.succeed("systemctl restart gradient-standalone-secrets.service")
assert machine.succeed("cat /var/lib/gradient-standalone/admin-password").strip() == password, \
    "secrets must not be regenerated once they exist"


def assert_postgresql_19_reads_marker_row_from_unclean_postgresql_18_data_directory():
    old = f"runuser -u postgres -- {POSTGRESQL_18_PACKAGE_PATH}/bin"
    socket = "-c listen_addresses= -c unix_socket_directories=/var/lib/postgresql"
    machine.succeed("systemctl stop gradient-server.service postgresql.service")
    machine.succeed(
        "rm -rf /var/lib/postgresql/19 "
        f"&& {old}/initdb -D /var/lib/postgresql/18 -U postgres "
        f"&& {old}/pg_ctl -D /var/lib/postgresql/18 -w -o '{socket}' start "
        f"&& {old}/psql -h /var/lib/postgresql -c 'CREATE TABLE marker_row AS SELECT 18 AS written_by' "
        f"&& {old}/pg_ctl -D /var/lib/postgresql/18 -m immediate stop"
    )
    machine.succeed("systemctl start postgresql.target gradient-server.service")
    psql = "runuser -u postgres -- psql -At -c"
    assert machine.succeed(f"{psql} 'SELECT written_by FROM marker_row'").strip() == "18"
    assert machine.succeed(f"{psql} 'SHOW server_version'").startswith("19.")
    analyzed = "SELECT last_analyze IS NOT NULL FROM pg_stat_user_tables WHERE relname = $$marker_row$$"
    assert machine.succeed(f"{psql} '{analyzed}'").strip() == "t"
    assert_serving(machine, BASE)


assert_postgresql_19_reads_marker_row_from_unclean_postgresql_18_data_directory()
