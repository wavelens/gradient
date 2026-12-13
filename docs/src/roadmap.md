<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Roadmap

Upcoming releases with the features of each.

<div class="timeline" markdown>

<div class="timeline-item now" markdown>

## v2.2.0

Gradient with easier use and better compatibility with existing tools.

<div class="grid cards" markdown>

-   :material-connection: **Better UX and Integration**

    A clearer web interface with fewer steps for everyday tasks. Closer integration with Git hosts, chat and other tools around the CI.

-   :material-server: **Support Larger Nodes**

    Better worker scoring can improve build placement on workers with many cores and large memory. Support clusters with many worker nodes.

-   :material-scale-balance: **Prioritization Controls**

    Admins control which projects get which share of the Gradient workers.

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
