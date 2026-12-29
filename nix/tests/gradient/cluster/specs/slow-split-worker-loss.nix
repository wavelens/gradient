/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  name = "slow-split-worker-loss";
  multiNodeEvaluation = true;
  loopCount = 24000000;
  derivations = builtins.listToAttrs (builtins.genList (i: {
    name = "p${toString i}";
    value = { };
  }) 24);
}
