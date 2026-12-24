<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Administration

Superusers open **Admin** in the header. Operations and lists in this area affect the whole instance.

| Tab | Content | Actions |
|---|---|---|
| Overview | Pending jobs, connected and draining workers, free disk space, running maintenance tasks. Open each tile to view the list. | **Run Deep GC**, **Enable Draining** |
| Workers | Registered workers each have a team or project, connection status, running jobs and drain status. | **Drain**, **Undrain**, **Drain All**, **Undrain All** |
| Storage | Free disk space, **Storage Backend**, storage size for each cache, project and task, evaluations kept per task and items that the last deep GC removed. `nix-store` Backend fields show **NARs Waiting For Import**, **NARs Blocked** and the latest import error. See [Store NARs in the Nix Store](../guides/store-nars-in-the-nix-store.md#import-status) | **Run GC Now**, **Run Deep GC** |
| Git host connections | **GitHub App** section with the App and one connection for each installation. **Instance Connections** section with the Gitea, Forgejo and GitLab connections. Tasks use these connections only with a [repository grant](../concepts/projects-and-tasks.md#repository-grants) from a superuser. Each connection row has its health: last event, refused signatures, token state and task count. | **Create on GitHub**, **Install on GitHub**, **Replace**, **New connection**, **Edit**, **Deliveries**, **Test**, **Delete**. See [Connect GitHub](../guides/github.md) |
| Notices | Notices at the top of the dashboard and the overview pages for signed-in users, and at the top of every project and cache page. Rows include level, time frame, creator. | **Create notice**, **Edit**, **Delete** |
| Settings | All server options, their flags, environment variables, values and source. Secret values stay hidden. | None. Change the option in the NixOS module or environment, then restart the server. |

## Private Projects and Caches

Superusers can open the pages of private projects and caches without a role. A banner on the project or cache page shows this. Changes and downloads from private caches still need a role.

## Draining

Draining can block new job dispatch on all server instances that share the database. Running evaluations wait. Database rows hold this flag across server restarts. The flag can stay on until superusers select **Disable Draining**. Admins can stop a server without draining. The server can requeue interrupted work at next start.

Start **Drain** on a single worker. That worker can finish the jobs in flight and receive no new jobs. The worker can keep its connection open. Use **Undrain** to end the drain. Team administrators can use the same button on the workers page for their team. A worker can also start a drain after `SIGTERM`. The **Draining** badge can show that state. The UI can omit the **Undrain** button. Worker restarts end the drain.

Use **Drain All** above the worker list to drain all workers in the instance at once, including offline workers. Offline workers can drain on connect.

Use **Undrain All** to end all drains that an admin started. It cannot end drains that workers started themselves.

**Deactivate** can stop a worker right away on the worker pages for a team and a project. The same action can abort running jobs. The confirmation message can suggest a drain first.

## Storage and GC

GC rounds delete evaluations over each task's **Keep Evaluations** limit and cached paths that expire. The rounds run on a timer. **Run GC Now** can start a round at once.

Deep GC passes scan storage for files without a reference from a database row. Those passes delete the files. The **Storage** tab contents show what the last completed deep GC deleted.

Size values come from the cached path of each task's build. Page loads recalculate them. Both tasks count a shared path toward their size.

Open **Settings** for a task and use **Delete old evaluations** in **Danger Zone** to delete old evaluations. Running evaluations and the latest completed evaluation remain.

**Event notifications** stays in the user menu for the time being.

## Related

- [Workers](../concepts/workers.md): Stop and drain workers
- [Caches](../concepts/caches.md#signing-key): Rotate signing keys
- [CLI](../reference/cli.md#administration): Run the same operations from the command line
