/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */
{
  outputs = { self, ... }: {
    packages."@system@".default = (import ./test-derivations.nix { system = "@system@"; }).tinyReferencesLargeDerivation;
  };
}
