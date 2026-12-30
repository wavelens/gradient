#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

# Write two lists of license IDs and names from ScanCode LicenseDB. The licenses that SPDX does not list go into scancode-licenses.json. The keys in scancode-licenses.json are the part after the LicenseRef-scancode- prefix. The backend and frontend use this file. The SPDX licenses and exceptions for the frontend go into spdx-licenses.json. ScanCode does not mark patent licenses as exceptions, but patent licenses appear as exceptions in SPDX. Change the pinned commit to update the lists, then check for the same SPDX ID in the backend spdx crate.

set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
scancode_commit="5c8c4c5b599bfe84c1b175504ac42602224ca7b1"
scancode_url="https://codeload.github.com/aboutcode-org/scancode-licensedb/tar.gz/$scancode_commit"
search_box="$repo_root/frontend/src/app/shared/spdx-license-search-box"
downloads="$(mktemp --directory)"
trap 'rm -r "$downloads"' EXIT

curl --fail --silent --show-error --location "$scancode_url" \
    | tar --extract --gzip --to-stdout --wildcards "*/docs/*.json" \
    | jq 'objects | select(.spdx_license_key)' > "$downloads/licensedb.json"

jq --null-input --sort-keys '
    [inputs
        | select(.spdx_license_key | startswith("LicenseRef-scancode-"))
        | {key: (.spdx_license_key | ltrimstr("LicenseRef-scancode-")), value: .name}]
    | from_entries
    | if length > 0 then . else error("no license found in the archive") end' \
    "$downloads/licensedb.json" > "$downloads/scancode-licenses.json"

jq --null-input --sort-keys '
    def is_exception: .is_exception or .category == "Patent License";
    def names(wanted): map(select(wanted) | {key: .spdx_license_key, value: .name}) | from_entries;
    [inputs | select((.spdx_license_key | startswith("LicenseRef-") | not) and (.is_deprecated | not))]
    | {licenses: names(is_exception | not), exceptions: names(is_exception)}
    | if (.licenses | length) > 0 and (.exceptions | length) > 0 then . else error("no SPDX license found in the archive") end' \
    "$downloads/licensedb.json" > "$downloads/spdx-licenses.json"

install -D -m 644 "$downloads/scancode-licenses.json" "$repo_root/backend/gradient-sbom/src/scancode-licenses.json"
install -D -m 644 "$downloads/scancode-licenses.json" "$search_box/scancode-licenses.json"
install -D -m 644 "$downloads/spdx-licenses.json" "$search_box/spdx-licenses.json"
