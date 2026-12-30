<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Members and Roles

Members and roles define who can access a project, cache, or team and what each person can do there. Projects, caches, and teams each have a separate member list. Open **Settings** in the header of a project, cache, or team page. Select **Members** in the side navigation. The URL is `/project/<name>/members/people`, `/caches/<name>/members/people`, or `/team/<name>/members/people`.

- Project pages and cache pages display **Settings** for members and instance admins. Members who can't change settings see the same button on those pages. Those members view settings pages in read-only mode. Team pages display **Settings** for all team members. Anonymous visitors and signed-in users without access don't see the buttons.
- Members with the `View` role see the page in read-only mode. They get no **Invite Member**, no role changes, and no **Remove**. **Leave** on their own row still works.

![Members](../assets/screenshots/members_and_roles.png)

This page can show up to four tabs.

| Tab | Content | Actions |
|---|---|---|
| People | Every person with access, their role and the source of that access: direct role, team grant, owner team or instance administrator | Change a direct role, **Remove** |
| Teams | Projects and caches only. Teams with a grant and the role their members get | **Grant Team**, change or revoke a grant |
| Pending | Only for people who can manage members. Open invitations and team grant requests | **Revoke** |
| Roles | Projects and caches only, members only. Built-in and custom roles | **New Role**: pick a name and single permissions |

Direct roles and team grants add up. A person has the permissions of all their roles.

## Invite Member

Use **Invite Member** to open a dialog with a username, a role, and a way to add the member.

- **Add now** can apply the role right away. Instance admins always have this option. On projects and caches, everyone who can manage members can use this option for people who already have access through team grants or owner teams.
- **Send invitation** can grant access only after acceptance of the invitation on the **Requests** page in the header user menu. Invitations expire after 7 days. A person can hold only one pending invitation per project, cache or team.
- The invited person can also receive the invitation link by email with [email](../reference/configuration.md#email) set.
- Projects and caches [declared in Nix](../guides/manage-with-nix.md) get their members from the configuration only.

## Remove a Member

The first step is a confirmation from **Remove** on the row in the People tab. Access rights that remain after removal appear in the dialog. People with team grants keep their team roles. Links to those team pages appear in the dialog as well. People who remove their own access return to the list of projects or caches.

The dialog also lists the API keys, SSH keys and workers that the person created in this project or cache. They keep working after the removal. Select the ones to delete along with the membership. Items without a known creator (such as keys from before release 2.2) and workers of teams don't appear in the list.

Use **Leave** on your own row to end a direct membership in a project, cache or team. The last person with `Admin` can't leave. Grant that role to another member first.

## Grant a Team

All teams on the server appear in the Teams tab **Grant Team**. Select a team and a role for team members. The grant form can also allow team workers to build. People who are not Admin in the chosen team create a request instead of an active grant. A team Admin must approve that request first. See [Teams](../concepts/teams.md#requests).

## Your Access

Use **Settings -> Access** (`/settings/access`) to list every project, cache and team the account can access, with the reason for each.

## Revoke Access or Deactivate Accounts

Instance administrators open **User access** in the user menu of `/admin/users`. Enter a username and select **View access**. This shows every project, cache, and team of that user, with the reason for each.

**Revoke All Access** deletes all direct roles in the user's projects and caches, all team memberships and all pending invitations to and from the user. Sessions, API keys, SSH keys and instance administrator status end too. Memberships from server settings and groups from the identity provider remain. The user can sign in again afterward.

**Deactivate Account** can block all further sign-ins. The same operation can also remove all sessions, API keys and SSH keys for that user. **Activate Account** can allow sign-in again, but deleted keys don't come back. Only server settings can change accounts that come from there. Neither operation can apply to the current account.

## Project Roles

Each project has three roles. The table below shows what each role allows.

| Role | Can |
|---|---|
| Admin | Everything: settings, members, roles, project deletion |
| Write | Tasks, products and releases, triggers, actions, evaluation, exec jobs, terminals of jobs without secrets, connections to Git hosts, workers without secrets, webhooks, cache subscriptions, the project SSH key, API keys and SSH keys of the project |
| View | View the project |

Roles map to individual permissions. Each permission covers one area of the project.

| Permission | Scope |
|---|---|
| `viewProject` | Seeing the project and its evaluations |
| `manageProjectSettings`, `deleteProject` | Editing or deleting the project |
| `manageMembers`, `manageRoles` | Inviting members, editing custom roles |
| `manageIntegrations`, `manageWebhooks` | Git host connections and webhooks for the project. Connection selections on a task need only `editTask`. |
| `manageWorkers`, `manageSubscriptions` | Workers and cache subscriptions |
| `manageSshKey` | Regenerate SSH keys, manage keys for Git hosts, and manage credentials for HTTPS Git |
| `createTask`, `editTask` | Creating and editing tasks |
| `editProducts` | Products, releases, answers to questions, published SBOMs, manufacturer, own licenses and lock file readers. The signing cache needs `manageProjectSettings`. See [Publish SBOMs for the Cyber Resilience Act](../guides/cyber-resilience-act.md). |
| `manageTriggers`, `manageActions` | Triggers and actions on tasks |
| `triggerEvaluation` | Starting and aborting evaluations |
| `openJobTerminal` | Shell, console, port forwarding, SSH login inside a running [exec job](../exec/terminals.md) |
| `runExecJob` | Starting an exec job by hand, running an exec job again, keeping the VM of an exec job running |
| `manageNotices` | Notices at the top of the project page |
| `useSecrets` | Changes that give code or people access to project secrets, see [Access to Secrets](#access-to-secrets) |
| `manageProjectApiAndLoginKeys` | Creating, editing, revoking and deleting API keys and SSH keys for login to the project |

!!! note
    Custom roles with `triggerEvaluation` and API keys with every project permission get `openJobTerminal` on upgrade from a release without `openJobTerminal`. API keys with a subset of permissions lose access to job terminals until their owner adds `openJobTerminal`. Remove `openJobTerminal` from custom roles that run evaluations but don't open terminals.

    Custom roles with `editTask` get `editProducts` on upgrade from a release without `editProducts`. API keys keep their old permissions. Add `editProducts` to the keys of CI jobs that publish SBOMs.

### Access to Secrets

Only Admins have `useSecrets` by default.

- Changes to an exec task require the `useSecrets` permission in a project with secrets. These changes include new repositories, overrides of flake inputs, moves to a project, copies of tasks and enabling exec jobs.
- A member with `triggerEvaluation` can evaluate every commit of the task repository. Exec jobs on those commits retrieve the secrets. Anyone with push access to the repository can reach the secrets.
- Teams can give their workers to every new project. Only callers with `manageWorkers` and `useSecrets` in a project can make such a team the owner.
- Workers with secrets and team workers need `useSecrets` in every project.
- Terminals and SSH logins need `useSecrets` and `openJobTerminal` when the job lists secrets.

## Cache Roles

Roles control what a member can do with a cache.

| Role | Can |
|---|---|
| Admin | Do everything |
| Write | See the cache, download and upload paths |
| View | See the cache and download paths |

Each role combines the permissions below.

| Permission | Scope |
|---|---|
| `viewCache` | Seeing the cache |
| `readStore`, `writeStore` | Downloading and uploading paths |
| `manageCacheSettings`, `deleteCache` | Editing or deleting the cache |
| `manageCacheKeys`, `manageUpstreamCaches` | Signing keys and upstream caches |
| `manageCacheMembers`, `manageCacheRoles` | Members and custom roles |
| `manageCacheSubscriptions` | Approving project subscriptions |
| `manageCacheWebhooks` | Cache webhooks |
| `manageCacheNotices` | Notices at the top of the cache page |

## Rules

- Edit and delete of built-in roles: not possible.
- Delete a custom role only after removal of all member assignments.
- Custom roles each contain `viewProject` or `viewCache`. Roles that leave one out get the missing one from the server.
- Keep at least one Admin per cache. Removal of the last Admin fails.
- Identity provider groups can supply roles. See [Set Up Single Sign-On](../guides/sso.md#3-map-groups-to-teams) for the mapping of groups to teams.

## Related

- [Share a Cache](../guides/share-a-cache.md) covers subscriptions and cache members
- [Caches](../concepts/caches.md#roles) describes the roles in context
