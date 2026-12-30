<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Settings

Settings exist at three levels. The levels are user, project, and cache. The fields of [Nix declaration](../guides/manage-with-nix.md) entities show as disabled and carry hint **This item is managed by the server configuration and cannot be changed here.** Declared items display **View** rather than **Edit**. **View** can open the same dialog with disabled fields.

![Project Settings](../assets/screenshots/project_settings.png)

## User Settings

Open **Settings** from the header.

| Page | Content | Actions |
|---|---|---|
| Profile | Username, full name, email | Edit fields. Choose a theme under **Appearance**. **Delete Account** |
| API Keys | The key, its permissions for all projects and caches and the entries of those projects and caches. The projects and caches that the key can access, the base URL for the API and an example of `curl` appear in **Access**. Only a key with no entries for a project or cache can provide **Create projects**. Keys cannot grant permissions that owners do not have on a project or cache. | **Create API Key**, **Access**, edit, revoke, delete |
| Sessions | All devices currently signed in | **Revoke** a single session |

The theme choice (**System**, **Light**, **Dark**) lives in the browser, not in the account.

Find **Requests** in the user menu in the header. The badge and dashboard show the same count of items that need a user decision. The items include invitations to projects, caches, and teams. Requests to subscribe to caches that belong to the user appear in the list. Requests for team grants on teams that belong to the user also appear in the list. A user can accept, decline, approve, or reject each request in the list.

![API Keys](../assets/screenshots/api_keys.png)

# Project Settings

Open **Settings** from the project page.

| Section | Content | Actions |
|---|---|---|
| General | Name, display name, description, visibility | Edit. **Hide Build Requests task** removes the task holding `gradient build` evaluations from task lists. The evaluations themselves continue to run |
| SSH Key | A key pair that Gradient can use to clone the project repository. This key is the identity of Gradient to the Git host, not a login key for Gradient. | Copy and add it as a deploy key on the Git host |
| HTTPS Credentials for Git | Host, username and last modified timestamp of each credential for Git fetch over HTTPS. The system does not display the password. | **Add Credential** and **Replace** take a host, a user name and either a password or an access token. **Delete** asks for confirmation first. Changes require the `manageSshKey` permission. Projects from a [Nix declaration](../reference/state.md) show a read-only list. |
| API Keys and SSH Keys | API keys and SSH keys that belong to the project instead of a user. Tools such as a deploy host log in with these keys. API keys can reach this project and the caches linked to the project. SSH keys carry their own project permissions. Build requests, evaluations and published SBOMs made with a key show its name. | **Create API Key**, **Add SSH Key**, edit, revoke, delete. Changes need the `manageProjectApiAndLoginKeys` permission. SSH keys also need SSH enabled on the server. |
| Danger Zone | | **Regenerate Key** invalidates the old key immediately. **Delete Project** removes the project |

The project settings pages share a side navigation. Navigation items include General, Members, Workers, Cache Subscriptions, Git host connections, Secrets, API Keys and SSH Keys, Event notifications and Notices. Only pages that a user can open appear in that list.

The **Notices** page can store a short message to show at the top of the project page. Each notice can carry a level (Info, Warning, Urgent), a title, an optional message and an optional time window. Web addresses in the message become links. Changes need `manageNotices` permission. Cache settings provide the same page for the cache page and need `manageCacheNotices` permission.

Anyone can read evaluations, builds, logs, outputs and status in a public project. Only project members can see names of people, workers, addresses and names of secrets.

Public projects and caches also appear in lists of projects and caches, search, and the command palette. The server option [`publicListing`](../reference/configuration.md) can turn off those lists. Only members, shared users, subscribers, and users who starred an item can find that item in that case. Stars and direct links still work for everyone.

## Cache Settings

**Settings** on the cache page.

| Field | Effect |
|---|---|
| Priority | Advertised to Nix clients in `nix-cache-info`. Lower values win, default `10` |
| Local Priority | Priority for clients from `services.gradient.http.localIps`. Empty: same as **Priority** |
| Max Storage (GB) | New evaluations wait while all writable caches in the project have less than 10 MiB free. Uploads from a build, ssh-ng, gRPC, or the API fail when free space in the cache is below the upload size plus 10 MiB. Only stored NAR files count. Paths count against all caches with the path. Caches drop a path from usage after `gc.narTtlHours` without a fetch of that path. `0` is unlimited. The value of this field relative to the instance-wide limit `cache.maxStorageGb` is **Instance limit**. |
| Pull-Through | Nix clients receive paths from the [upstream caches](../concepts/caches.md#pull-through) through the cache. Unchecked: only paths the cache holds |
| Visibility | Public caches hand out paths without credentials |
| Signing Key | Current public keys and their start dates, plus retired keys. Use **Rotate Key** to make a new key pair. See [Signing Key](../concepts/caches.md#signing-key). |

The items in the side navigation for cache settings also include **Members**, **Upstream Caches**, **API Keys**, **Subscriptions**, **Webhooks** and **Notices**. The items on the cache page include **NARs**.

API keys for a cache appear on its **API Keys** page. These keys can access only that cache. Changes need the `manageCacheKeys` permission.

The pin button on the NARs tab can keep a path beyond garbage collection. This works regardless of gc.narTtlHours. A popup can ask whether to pin only this path or all paths that the path can reference. The Pinned column can show which user pinned a path. Filters can show only pinned paths. They can also show only unpinned paths.

![Cache NARs](../assets/screenshots/cache_nars.png)

## Related

- [Members and Roles](members-and-roles.md) covers members, invitations and permissions
- [Caches](../concepts/caches.md) explains upstream caches and substitution order
- [Share a Cache](../guides/share-a-cache.md) shows subscriptions and netrc
