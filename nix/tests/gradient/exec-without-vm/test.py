# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

# Workers that set exec.runWithoutVm start an agent for each exec job as a dedicated systemd
# service on the host. The worker user can start and stop those services. Each service can receive
# a socket from systemd and run as user gradient-exec. The service can read the job source and
# leave no files after a stop.

INSTANCE = "0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b"
UNIT = f"gradient-host-agent@{INSTANCE}.service"
SOURCE = f"/var/lib/gradient-worker/host-agent-sources/{INSTANCE}"
SOCKET = f"/run/gradient-host-agent/{INSTANCE}.sock"


def as_worker(command):
    return f"runuser -u gradient-worker -- {command}"


machine.wait_for_unit("multi-user.target")

machine.succeed(as_worker(f"sh -c 'umask 027 && mkdir {SOURCE} && echo printer > {SOURCE}/job.txt'"))
assert machine.succeed(f"stat -c '%G' {SOURCE}/job.txt").strip() == "gradient-exec"

machine.succeed(as_worker(f"systemctl start {UNIT}"))
machine.wait_for_unit(UNIT)
machine.wait_until_succeeds(f"journalctl -u {UNIT} | grep -q 'waiting for the worker on the socket from systemd'")
assert machine.succeed(f"stat -c '%U %a' {SOCKET}").strip() == "gradient-worker 600"
assert machine.succeed(f"systemctl show -P User {UNIT}").strip() == "gradient-exec"

pid = machine.succeed(f"systemctl show -P MainPID {UNIT}").strip()
assert machine.succeed(f"nsenter -t {pid} -m cat /run/gradient-work-source/job.txt").strip() == "printer"
machine.succeed(f"nsenter -t {pid} -m -S $(id -u gradient-exec) -G $(id -g gradient-exec) cat /run/gradient-work-source/job.txt")
machine.succeed(f"nsenter -t {pid} -m -S $(id -u gradient-exec) -G $(id -g gradient-exec) touch /work/out /home/gradient/out /run/gradient/out")

unit_path = machine.succeed(f"tr '\\0' '\\n' < /proc/{pid}/environ | sed -n 's/^PATH=//p'").strip()
for program in ["gradient-upload", "gradient-phase", "gradient", "bash", "setsid", "git", "nix"]:
    machine.succeed(f"nsenter -t {pid} -m env PATH={unit_path} sh -c 'command -v {program}'")

cgroup = machine.succeed(f"systemctl show -P ControlGroup {UNIT}").strip()
machine.succeed(as_worker(f"grep -q oom_kill '/sys/fs/cgroup{cgroup}/memory.events'"))

OTHER_UNIT = "systemd-journald.service"
for verb, unit in [
    ("stop", OTHER_UNIT),
    ("restart", UNIT),
    ("start", "gradient-host-agent@0.service"),
    ("start", f"gradient-host-agent@{INSTANCE}0.service"),
]:
    refused = machine.fail(as_worker(f"systemctl --no-ask-password {verb} {unit} 2>&1"))
    assert "authentication required" in refused.lower() or "access denied" in refused.lower(), f"{verb} {unit}: {refused}"
for unit in [OTHER_UNIT, UNIT]:
    machine.succeed(f"systemctl is-active {unit}")
machine.succeed(as_worker(f"systemctl stop {UNIT}"))
machine.fail(f"systemctl is-active {UNIT}")
machine.fail(f"test -e {SOCKET}")
machine.fail(f"test -e /var/lib/gradient-host-agent/{INSTANCE}")

machine.succeed(as_worker(f"systemctl start gradient-host-agent@{INSTANCE}.socket"))
machine.succeed(as_worker(f"systemctl stop gradient-host-agent@{INSTANCE}.socket"))
