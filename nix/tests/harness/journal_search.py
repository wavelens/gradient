# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

import shlex


# A pipe to `grep -q` can stop journalctl early with an error. Wrong unit names produce no output at all. Checks for missing lines pass in both cases.
def count_unit_lines_with_text(node, unit, text, since=None):
    window = f" --since={shlex.quote(since)}" if since else ""
    return int(node.succeed(
        f"journalctl -q -u {shlex.quote(unit)} --no-pager{window} > /tmp/unit_journal.txt"
        " && test -s /tmp/unit_journal.txt"
        f" && {{ grep -cF -- {shlex.quote(text)} /tmp/unit_journal.txt || test $? = 1; }}"
    ))
