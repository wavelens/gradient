<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Declarative State

Gradient supports declaring State in Nix under `services.gradient.state`. Each startup applies this state to the server. Entities that come from Nix appear as read-only in the UI, so the Nix configuration acts as the single source of truth.

```mermaid
flowchart LR
    nix[NixOS configuration] -- validated at build time --> server[Gradient]
    server -- export --> nix
```

## Declarable Entities

| Entity | Content |
|---|---|
| Users | Accounts with a password or OIDC-only login, plus superusers |
| Projects | Member lists, an SSH key, workers, cache subscriptions, and SBOM settings |
| Tasks | Repository, wildcard, triggers, actions, products, and concurrency settings |
| Connections to Git Hosts | Connections to a Git host for incoming events and outgoing status updates |
| Caches | Signing key, upstream caches, and members |
| Roles | Custom roles for projects and caches |
| Teams | Members, OIDC and SCIM groups, and grants on projects and caches |
| API Keys | Scoped keys, with the token hash read from a secret file |
| Workers | Workers at the project level and the team level |

## UI-Managed and Nix-Managed

| | Created in the UI | Declared in Nix |
|---|---|---|
| Editing | Through the UI and the API | Through Nix alone. The UI shows the controls but keeps them disabled |
| Removal | Via the delete button | By dropping the entry from Nix, after which the next start deletes it |
| Validation | At save time | During the NixOS configuration build |
| Activate / Deactivate | Through the UI and the API | Through the UI as well, for caches, upstream caches and workers. The declared value comes back on the next start |

Both kinds coexist. A declared project can include tasks that the UI created. A declared task can include products that the UI created. Custom licenses for SBOM, readers of lock files and file patterns work the same way.

## Validation

State declarations can be checked while the NixOS configuration builds. Enable this through `services.gradient.state.validate`, which is on by default. The check catches unknown users or projects, duplicate ids, and broken references. Errors surface at build time rather than at server start.

## Secrets

The Nix store never uses secret material. Every `*_file` option holds a path on the server as a string, commonly managed with sops-nix or agenix. The server loads these files at startup.

| Option | Content | Generate |
|---|---|---|
| `users.<name>.password_file` | Argon2id hash of the password | `gradient hash > alice-password` |
| `projects.<name>.private_key_file` | SSH private key for cloning | `ssh-keygen -t ed25519 -N "" -C gradient-acme -f acme-ssh-key` |
| `projects.<name>.git_https_credentials.*.password_file` | Password or access token for Git over HTTPS | From the Git host |
| `caches.<name>.signing_key_file` | Nix signing key, base64 only | `nix-store --generate-binary-cache-key main main-key main-key.pub`, then `sed -i 's/^[^:]*://' main-key` |
| `api_keys.<name>.key_file` | SHA-256 hex digest of the token, without `GRAD` | See [API Key Files](#api-key-files) |
| `workers.<name>.token_file` | Worker registration token | `openssl rand -base64 48` |
| `git_host_connections.<name>.secret_file` | Webhook secret shared with the Git host | `openssl rand -hex 32` |
| `git_host_connections.<name>.access_token_file` | Git host access token | From the Git host |

- Run `gradient hash` to enter the password twice and get the hash. Piping a password through `<<<` puts a trailing newline into the hash, and later sign-ins then fail.
- Upload `acme-ssh-key.pub` to the Git host as the deploy key.
- `nix-store` writes the key as `main:<key>`. Store only the key in the file, without the `main:` prefix. Gradient can derive the public key itself.
- Users without `password_file` can sign in only through external login providers such as OIDC. List the user's issuer and subject for that provider in `sign_in_identities`. Email never links users in the state file. Server logs show the issuer and subject of rejected sign-ins.
- Servers skip a declared user when another method (registration, SCIM, external sign-in) created an account with that username or email address. They log an error. They skip the memberships for that user too. Set `existing_account_id` to intentionally adopt such an account. This setting removes the password, sessions, undeclared API keys, memberships, invitations, external ID links and SCIM external ID of that account.

### API Key Files

The server stores only a digest of each API key. Put that digest in `key_file`. Clients send the token with a `GRAD` prefix.

Keys with `project = null` can also list `cache_permissions` such as `readStore`. Those keys then receive these permissions on all caches where their owners are members. Examples include fetching from a private cache through the netrc file.

```sh
gradient generate apikey
```

The command outputs two values: the `API token` for clients (`Authorization: Bearer GRAD...`) and the `key_file digest` for the `key_file`.

??? note "Without the CLI"
    ```sh
    TOKEN=$(openssl rand -hex 32)
    printf %s "$TOKEN" | sha256sum | cut -d' ' -f1 > ci-key # (1)!
    echo "GRAD$TOKEN"
    ```

    1.  `printf %s` excludes the trailing newline from the digest.

## Takeover

A state entry can have the name of a project, cache, team or role that a user created in the UI. Gradient then manages that entity through the state file. Members, invitations, keys, workers, webhooks and cache subscriptions from before can stay.

- Set `id` to the UUID of the existing entity to confirm the takeover.
- Entries without an `id` still take over the entity in this release. The server log can show a warning with the UUID and the remaining access.
- The next release refuses takeovers without an `id`.

## Rename

State entries match database rows by name. Entries with a changed `name` and no `id` delete the old entity and create a new one. Renamed caches start empty. Clients can't retrieve paths from the old cache.

Projects, caches, tasks, teams and roles accept an `id` with the UUID of an existing entity. Find the UUID of a project, cache or task in the danger zone of the settings page. The `GET /api/v1/admin/state` export has the UUID of every entity. Use an `id` with a changed `name` to rename the entity in place.

```nix
services.gradient.state.caches.some-cache = {
  id = "bae05ff2-30a1-40b3-993a-7e16d4fcd83c"; # (1)!
  created_by = "alice";
  signing_key_file = "/run/secrets/main-cache-key";
};
```

1.  The UUID of a cache that previously had the name `main`.

- A new UUID from `uuidgen` can only match new entities. A new UUID and a new `name` together create a new entity and delete the old entity.
- The cache URL and the signing key name for the cache change with the cache name. Update the substituter URL and `trusted-public-keys` in Nix clients.
- Tasks can't move to another project.
- Rename controls for entities that the UI created sit in the Danger Zone on the settings page.
- Changes to `username` rename the account and leave `email` unchanged. Changes to both at once create a new account and delete the old one. Set `existing_account_id` to rename the account in that case.
- If the new `username` or `email` already belong to another account, the declared user can keep the old value. All other fields update and the server logs show an error.
- Registrations with that `username` or `email` and an address that was never verified don't block the declared user. The server can delete those registrations.

## Removal

`services.gradient.state.delete` controls removal of users, roles, projects, tasks, products, caches, teams, workers and connections to Git hosts that no longer exist in the configuration. It's enabled by default. Disabling it leaves those entities in the database and editable in the UI. Users and workers become inactive and users lose their superuser rights. API keys removed from the configuration are always deleted.

Only the objects listed here fall under this option. Entries inside a declared object (cache roles, triggers, actions, secrets, task repositories) always follow the declaration, even with `delete = false` enabled.

These entities remain even with the option on.

- The server can keep a user as long as projects, tasks, task actions, caches, webhooks, or connections to a Git host still specify that user as the creator. The server can delete the user at the next startup once no entities still specify that user.
- Roles that members or teams still hold.
- **Published SBOMs**: Projects, tasks and products with published SBOMs stay. They become editable in the UI. The server log can show a warning with the name and the number of published SBOMs.
- **Licenses in Use**: SBOM answers that point to a custom license keep that license unchanged. Users can edit the license in the UI.

## Export

A `GET /api/v1/admin/state` request returns the live configuration in the `services.gradient.state` format. This output can serve as a starting point for a Nix setup built through the UI.

Accounts that the state file doesn't manage (for example, accounts created through registration) don't show up in the export. The export omits `members` lists that contain those accounts. Existing memberships stay unchanged without that line. API keys for these accounts don't appear either. Comments at the top of the file list everything that the export omitted.

## Related

- [State reference](../reference/state.md): all options, each with examples
- [Projects and Tasks](projects-and-tasks.md): definitions of these entities
