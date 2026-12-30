/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

builtins.head (builtins.match ".*BUILT_IN_PATTERNS_MARKER: &str = \"([^\"]+)\".*" (builtins.readFile ../../../backend/gradient-wire/src/constants.rs))
