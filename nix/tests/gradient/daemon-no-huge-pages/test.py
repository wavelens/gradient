# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

machine.wait_for_unit("nix-daemon.socket")
machine.succeed("grep -F '[madvise]' /sys/kernel/mm/transparent_hugepage/enabled")
machine.succeed("mkfifo -m 666 /tmp/finish_build")
machine.succeed(f"NIX_REMOTE=daemon nix-build --no-out-link {BUILDS} > /tmp/results 2> /dev/console & echo $! > /tmp/nix_build")

machine.wait_until_succeeds("test -s /tmp/connection_process", timeout=60)
memory = machine.succeed("cat /proc/$(cat /tmp/connection_process)/smaps")
with subtest("The daemon process of a connection requests no huge pages"):
    requested = [line for line in memory.splitlines() if line.startswith("VmFlags:") and "hg" in line.split()]
    assert "libmimalloc" in memory and not requested, requested

machine.succeed("echo > /tmp/finish_build")
machine.wait_until_fails("kill -0 $(cat /tmp/nix_build)", timeout=60)
with subtest("Builders keep the huge page setting of the host"):
    results = machine.succeed("cat /tmp/results").split()
    host_setting = machine.succeed("grep THP_enabled: /proc/self/status")
    assert [machine.succeed(f"cat {result}") for result in results] == [host_setting] * 2, results
