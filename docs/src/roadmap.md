<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Roadmap

Upcoming releases with the features of each.

<div class="timeline" markdown>

<div class="timeline-item now" markdown>

## v2.2.0

Plugins extend Gradient.

<div class="grid cards" markdown>

-   :material-puzzle: **Gradient Plugins**

    Plugins written in Rust and compiled to WebAssembly. Administrators load them through the web interface. No rebuild or restart of Gradient.

-   :material-rss: **Channel Support**

    Gradient can publish a Nix channel from the latest successful evaluation of a task. Hosts subscribe with `nix-channel --add` and fetch binaries from the Gradient cache.

</div>

</div>

<div class="timeline-item next" markdown>

## v3.0.0

Gradient without a single point of failure.

<div class="grid cards" markdown>

-   :material-server-plus: **High Availability**

    A group of Gradient servers can run an instance. Builds, caches and the web interface stay up during the failure or update of a server.

-   :material-earth: **Federation**

    Gradient instances connect to each other. Builds and caches flow between instances. Other instances rebuild no path that an instance already built.

</div>

</div>

</div>

## Feedback

Ideas and votes on the roadmap go to [GitHub Discussions](https://github.com/wavelens/gradient/discussions) or the Matrix room [#gradient-ci:matrix.org](https://matrix.to/#/#gradient-ci:matrix.org).
