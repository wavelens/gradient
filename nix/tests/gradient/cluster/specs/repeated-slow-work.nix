/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  name = "repeated-slow-work";
  multiNodeEvaluation = true;
  commonLoopCount = 72000000;
  derivations = builtins.listToAttrs (builtins.genList (i: {
    name = "p${toString i}";
    value = { };
  }) 12);
}
