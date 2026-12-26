# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

BASE = "http://server"

banner("Build content-addressed, impure and dynamic derivations")
server.wait_for_unit("git-daemon.service")
server.succeed(
    f"{GIT} init -b main /var/lib/git/derivations "
    f"&& install -m644 {DERIVATIONS_FLAKE} /var/lib/git/derivations/flake.nix "
    f"&& {GIT} -C /var/lib/git/derivations add flake.nix "
    f"&& {GIT} -C /var/lib/git/derivations -c user.name=t -c user.email=t@t commit -m init "
    "&& chown -R git:git /var/lib/git/derivations"
)
server.wait_for_unit("gradient-server.service")
server.wait_for_open_port(3000)
wait_workers_ready()
token = login(server, BASE, "admin_password")

eval_id = api(server, BASE, "POST", "tasks/project/derivations/evaluate", token)["id"]
wait_for_green_evaluation(server, BASE, token, eval_id, timeout=300)

page = api(server, BASE, "GET", f"tasks/project/derivations/entry-points?evaluation_id={eval_id}&limit=100", token)
statuses = {
    entry_point["eval"].rsplit(".", 1)[1]: entry_point["build_status"]
    for entry_point in page["entry_points"]
    if entry_point["eval"].startswith("packages.")
}
expected = dict.fromkeys(["inputAddressed", "impure", "dynamicDerivation"], "Completed")
assert statuses == expected, page["entry_points"]

banner("Eval test PASSED")
