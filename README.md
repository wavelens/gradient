<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

<p align="center"><img src="logo/logo-outlined.svg" alt="" width="160"></p>
<h1 align="center">Gradient</h1>

<p align="center"><b>Nix-CI for Teams.</b> Every flake built once, on any machine, cached for everyone.</p>

<p align="center">
  <a href="https://gradient.ci">🏠 gradient.ci</a>
  •
  <a href="https://gradient.ci/docs/get-started/quick-start/">🚀 Quick Start</a>
  •
  <a href="https://gradient.ci/docs">📖 Documentation</a>
  •
  <a href="https://public.gradient.ci">🌐 Public Instance</a>
  •
  <a href="https://wavelens.github.io/gradient-search">🔍 Options Search</a>
  •
  <a href="https://matrix.to/#/#gradient-ci:matrix.org">💬 Matrix Chat</a>
  •
  <sup><a href="https://public.gradient.ci/project/gradient/task/main">
    <img src="https://public.gradient.ci/api/v1/tasks/gradient/main/badge" alt="Gradient Badge" align="middle">
  </a></sup>
</p>

![Gradient](./docs/src/assets/screenshots/gradient.png)

<p align="center"><a href="./docs/gallery.md">📸 Screenshot Gallery</a></p>


https://github.com/user-attachments/assets/bd733d97-fd8b-4439-b880-04387ba1e073

Gradient evaluates and builds Nix flakes on a pool of workers, starts builds while the evaluation is still running and serves every result from a built-in binary cache.

## Features

| | |
|---|---|
| **[Git Host Integration](https://gradient.ci/docs/guides/github/)** | GitHub, Gitea / Forgejo and GitLab: builds on push and pull request. Sends status checks back |
| **[CI for NixOS](https://gradient.ci/nixos-ci/)** | Every machine configuration and NixOS VM test built and cached on each commit |
| **[Build Before Pushing](https://gradient.ci/docs/guides/build-before-push/)** | Uncommitted changes built on the CI workers with `gradient build` |
| **[Built-in Binary Cache](https://gradient.ci/docs/concepts/caches/)** | Per-project caches with S3 storage, signing and sharing between projects |
| **[Scales With Workers](https://gradient.ci/docs/concepts/workers/)** | Evaluation and builds both run on workers; each added machine adds capacity |
| **[MCP Server](https://gradient.ci/docs/guides/mcp/)** | Failed builds, logs and evaluations, readable by any AI assistant |
| **[Pull Deployment](https://gradient.ci/docs/guides/pull-deployment/)** | Machines fetch and switch to their latest built NixOS configuration on their own |
| **[Gradient Exec](https://gradient.ci/docs/exec/)** | Deployments, GPU jobs and scripts outside the Nix sandbox, each in a fresh virtual machine. Access control for every task, worker and role |
| **[Declarative Setup](https://gradient.ci/docs/reference/state/)** | Users, projects, caches and workers as NixOS options, validated at build time |
| **[SSO and Teams](https://gradient.ci/docs/guides/sso/)** | OIDC login, SCIM provisioning, roles and invites per project and cache |

## Ways to Use Gradient

| | For | Status |
|---|---|---|
| **[Free Instance](https://public.gradient.ci)** | Public repositories. Hosted Nix CI with a 10 GiB cache. Builds run on runners for GitHub Actions. No server or agent required. | Live |
| **[Self-Hosted](https://gradient.ci/docs/get-started/quick-start/)** | Any repository on an own NixOS server. Free under AGPL-3.0. | Live |
| **[Build Servers](https://servers.gradient.ci)** | x86_64 and aarch64 build servers on demand for any Gradient server. Prepaid, €0.12 net per vCPU-hour. Customers in the EU. | Live |
| **[Managed Nix CI](https://gradient.ci/hosted/)** | Private repositories on a GDPR (DSGVO) compliant hosted instance in Germany. No own server needed. | Waitlist. Closed beta from February 2027. |

## Support and Migration

Wavelens GmbH develops Gradient and offers paid services for businesses.

- **[Support Plans](https://gradient.ci/support/)**: Guaranteed response times, long-term support for a release line and a commercial license as an alternative to the AGPL.
- **[Hydra Migration](https://gradient.ci/migrate/hydra/)**: Hydra jobsets moved to a self-hosted Gradient server, with both running side by side before the switch.
- Migration from buildbot-nix and other CI systems on request.

Requests through the [contact form](https://gradient.ci/contact/) or info@wavelens.io. Prices on [gradient.ci/pricing](https://gradient.ci/pricing/).

## CLI

[Download Gradient CLI](https://public.gradient.ci/api/v1/tasks/gradient/main/entry-point-downloads?eval=packages.x86_64-linux.gradient-cli-static&filename=gradient): a static Linux binary, no Nix needed. Build uncommitted changes on the CI workers:

```sh
# Install Gradient
curl -fLo gradient "https://public.gradient.ci/api/v1/tasks/gradient/main/entry-point-downloads?eval=packages.x86_64-linux.gradient-cli-static&filename=gradient"
chmod +x gradient && sudo mv gradient /usr/local/bin/
# or via Nix: nix run github:wavelens/gradient/latest#gradient-cli-full -- [flags]

gradient login https://gradient.example.com
gradient build .#hello
```

All commands: [CLI Reference](https://gradient.ci/docs/reference/cli/).

## Benchmark

<a href="https://wavelens.github.io/nix-perf/scheduler/index.html"><picture><source media="(prefers-color-scheme: dark)" srcset="https://wavelens.github.io/nix-perf/scheduler/summary-by-topic-dark.svg"><img alt="Scheduler Benchmark: summary by topic" src="https://wavelens.github.io/nix-perf/scheduler/summary-by-topic-light.svg"></picture></a>

<a href="https://wavelens.github.io/nix-perf/cache/index.html"><picture><source media="(prefers-color-scheme: dark)" srcset="https://wavelens.github.io/nix-perf/cache/summary-by-topic-dark.svg"><img alt="Binary Cache Benchmark: summary by topic" src="https://wavelens.github.io/nix-perf/cache/summary-by-topic-light.svg"></picture></a>

## Compared to Hydra and GitHub Actions

| | [Hydra](https://github.com/NixOS/hydra) | GitHub Actions + [Cachix](https://www.cachix.org) | Gradient |
|---|---|---|---|
| Build start | After the whole evaluation | After the whole evaluation | While the evaluation is still running |
| Evaluation | On the server, limited by one machine | Inside each job, limited by the runner | On workers, scales with them |
| Evaluation speed | Fast | Slow | Fastest available |
| Building Order | Round Robin | single Worker | Maximum CPU Load, Minimal Network Traffic, Memory / OOM aware |
| Import from derivation (IFD) | Not activly supported | Built by the runner inside the job | Built on the workers as shared builds, cached and logged like any build |
| [Wildcard Support](https://gradient.ci/docs/reference/wildcards/) | No | No | Yes |
| Nix store | Kept on the server and builders | Empty on every job; each job downloads its closure again | Kept on the workers between builds |
| Build outputs | Everything through the server | Pushed from the runner to Cachix | Large outputs go from worker straight to S3 |
| Server host | Needs a writable Nix store | Hosted by GitHub | Needs no Nix store, Micro-VM ready |
| Heavy builds | Static machine list with speed factors | Fixed runner sizes | Scoring system places them by predicted memory, learned from past builds |
| Remote building over SSH | Not available | Not available | [`ssh-ng://` store](https://gradient.ci/docs/guides/build-remotely/) for `nixos-rebuild --build-host` and `nix copy` straight to the CI workers |
| Private caches | One store for the whole instance | Free plan: 5 GB, filled quickly by full closures | Per-project caches with access control, on own S3 or disk storage |
| Sign-in | Local accounts, LDAP, OIDC with roles for the whole instance | GitHub accounts | [OIDC](https://gradient.ci/docs/guides/sso/) with provider groups mapped to roles per project, SCIM provisioning |
| Integrations | Minimal JSON API | GitHub only | REST API, webhooks, Git Integrations and MCP server |
| Web UI | Server-rendered pages | GitHub job logs | Responsive UI with live log streaming |
| Exec jobs | Not available | builtin | [Gradient Exec](https://gradient.ci/docs/exec/) |
| Stars | ![](https://img.shields.io/github/stars/NixOS/hydra?style=for-the-badge&labelColor=rgba(225%2C227%2C232%2C0.82)&color=rgba(30%2C34%2C42%2C1)&label=high) | - | ![](https://img.shields.io/github/stars/wavelens/gradient?style=for-the-badge&labelColor=rgba(225%2C227%2C232%2C0.82)&color=rgba(30%2C34%2C42%2C1)&label=low) |

## Installation

A NixOS module sets up the server, a local worker, PostgreSQL and the reverse proxy. The [Quick Start](https://gradient.ci/docs/get-started/quick-start/) walks through the setup in three steps.

For a first try on a personal repository, the [Standalone](https://gradient.ci/docs/get-started/standalone/) instance is running everything in one container or VM:

```sh
docker run -dt --name gradient --privileged --cgroupns=host -p 127.0.0.1:8080:80 -v gradient:/var/lib ghcr.io/wavelens/gradient-standalone
# or
nix run github:wavelens/gradient/latest#standalone
```

Pre-built Gradient packages:

```text
URL:        https://public.gradient.ci/cache/main
Public Key: public.gradient.ci-main:qmxRE+saUvhNa3jqaCMWje+feVU77TjABchZrPGf7A8=
```

## API

A REST API backs the web UI and the CLI: [OpenAPI spec](./docs/gradient-api.yaml), [Swagger UI](https://petstore.swagger.io/?url=https://raw.githubusercontent.com/wavelens/gradient/main/docs/gradient-api.yaml).

## Roadmap

Planned releases in the [Roadmap](https://gradient.ci/docs/roadmap/). Feedback in [GitHub Discussions](https://github.com/wavelens/gradient/discussions) or on [Matrix](https://matrix.to/#/#gradient-ci:matrix.org).

## Contributing

Contributions are welcome: see the [Contributing Guidelines](CONTRIBUTING.md) and the [Contributor Docs](https://gradient.ci/docs/contributors/).

## Project

- **[Support](SUPPORT.md)**: community help, long-term and commercial support, also on [gradient.ci/support](https://gradient.ci/support/).
- **[Security Policy](SECURITY.md)**: private vulnerability reports.
- **[Privacy](PRIVACY.md)**: no telemetry, all data self-hosted.
- **[Governance](GOVERNANCE.md)**: roles, maintainers and decisions.
- **[Accessibility](ACCESSIBILITY.md)**: web UI support and barrier reports.

## License

[AGPL-3.0-only](./LICENSE), with license notices following the [REUSE guidelines](https://reuse.software/). Developed by [Wavelens GmbH](https://wavelens.io).
