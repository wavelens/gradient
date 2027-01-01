/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

let
  build = name: attrs: script: derivation ({
    inherit name;
    system = builtins.currentSystem;
    builder = "/bin/sh";
    args = [
      "-euc"
      ''
        while read -r line; do
          case "$line" in THP_enabled:*) echo "$line" ;; esac
        done < /proc/self/status > "$out"
        ${script}
      ''
    ];
  } // attrs);
in
[
  (build "sandboxed" { } "")
  (build "unsandboxed" { __noChroot = true; } ''
    echo "$PPID" > /tmp/connection_process
    read -r line < /tmp/finish_build
  '')
]
