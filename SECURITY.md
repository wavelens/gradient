<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Security Policy

## Supported Versions

Security patches land on `main` and in the latest release. Older releases get backports only under [long-term support](./SUPPORT.md#long-term-support).

## Reporting a Vulnerability

- Report privately through [GitHub Security Advisories](https://github.com/wavelens/gradient/security/advisories/new), or by mail to info@wavelens.io. Encrypt mail with the [Wavelens OpenPGP key](https://keys.openpgp.org/vks/v1/by-fingerprint/2103920081DC6FA0D5E04BD058A306D37850EA50), fingerprint `2103 9200 81DC 6FA0 D5E0 4BD0 58A3 06D3 7850 EA50`.
- Never open a public issue or pull request for a vulnerability.
- Include the affected version, the component (server, worker, frontend, CLI, NixOS module) and steps to reproduce.
- A [diagnostic report](https://wavelens.github.io/gradient/guides/diagnostic-report/) can go into the advisory. Keep identities anonymized unless they matter for the issue.

Maintainers confirm the report, agree on a disclosure date with the reporter and publish an advisory together with the fix.

Wavelens must report actively exploited vulnerabilities and significant incidents to ENISA and BSI's CERT-Bund. The EU Cyber Resilience Act rules require this reporting.
