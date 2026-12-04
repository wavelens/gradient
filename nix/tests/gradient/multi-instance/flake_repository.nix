/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */
{
  outputs = { self, ... }: {
    packages."@system@".default = builtins.derivation {
      name = "gate-blocker";
      system = "@system@";
      builder = "/bin/sh";
      args = [ "-c" "echo before the gate && read line < /run/sandboxPipeDir/gate && echo \"$line\" > $out && echo after the gate" ];
    };
  };
}
