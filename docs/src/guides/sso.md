<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Set Up Single Sign-On

Sign-in through the company identity provider (Keycloak, Kanidm, Authentik, Okta, Entra ID), with team memberships from the provider's groups.

**Requirements:**

- An identity provider with OpenID Connect
- SCIM support in the provider (Okta, Entra ID), for provisioning only

## 1. Register Gradient in the Provider

Set up an OIDC client on the provider side. Gradient needs the following configuration.

| Setting | Value |
|---|---|
| Redirect URL | `https://gradient.example.com/api/v1/auth/oidc/callback` |
| Scopes | `openid`, `email`, `profile`, plus `groups` for team mapping |
| PKCE | `S256`. Gradient always sends PKCE |

The client secret belongs in a file on the server.

The provider must send the `email_verified` claim with the value `true` for each user. Accounts from SCIM need this claim on first sign-in.

The username of a new account is the value of the `preferred_username` claim, or of the `sub` claim when absent. Valid usernames have 2 to 128 characters and can use ASCII letters, digits, `@`, `.`, `_` and `-`. Both ends require a letter or a digit. Other values fail sign-in.

## 2. Enable OIDC

```nix
services.gradient.oidc = {
  enable = true;
  discoveryUrl = "https://auth.example.com"; # (1)!
  clientId = "gradient";
  clientSecretFile = "/run/secrets/gradient-oidc-secret";
  scopes = [ "openid" "email" "profile" "groups" ]; # (2)!
  required = true; # (3)!
};
```

1. All provider endpoints come from `<discoveryUrl>/.well-known/openid-configuration`.
2. The `groups` scope is off by default. Providers that support it need `groups` here for [team mapping](#3-map-groups-to-teams).
3. With `required = true`, the username and password form disappear. Omit it to keep both login methods.

## 3. Map Groups to Teams

Each [team](../concepts/teams.md) can follow one provider group. Team grants then control which projects and caches its members can access.

=== "UI"

    Superusers can set **OIDC group** on the team's **Settings** page.

=== "Declarative"

    ```nix
    services.gradient.state.teams.acme-eng = {
      display_name = "ACME Engineering";
      oidc_group = "acme-eng";
    };
    services.gradient.state.projects.acme.teams = [
      { team = "acme-eng"; role = "Write"; workers = false; }
    ];
    ```

- Users with `acme-eng` in the claim join the team at sign-in.
- Users without that group in the claim leave the team at the next sign-in, including Admins from the group. The last Admin of the team stays.
- Manually added members stay.
- A sign-in without a `groups` claim changes no team. The server log can show a warning.
- Members from the group can leave only through the provider. Removal by hand fails while the team follows the group.

## 4. Provision with SCIM

SCIM provisioning is optional. The identity provider can create, update and disable Gradient accounts before anyone signs in for the first time. Group changes take effect immediately.

Only SCIM can report people that the identity provider removed. Instances without SCIM end each session from an external sign-in one day after sign-in. API keys, SSH keys and CLI sessions stay valid until an admin deactivates the account.

```nix
services.gradient.scim = {
  enable = true;
  tokenFile = "/run/secrets/gradient-scim-token"; # (1)!
};

services.gradient.state.teams.acme-eng.scim_group = "acme-eng";
```

1. Any random string (for example, `openssl rand -hex 32`). Set this value as the bearer token in the provider. Gradient can read the file at startup. Restart `gradient-server` after a token change.

Configure the provider with the SCIM base URL `https://gradient.example.com/scim/v2` and the bearer token. Turn on pushing of users, profile updates and groups.

SCIM can manage the accounts that SCIM created and the accounts that sign in through the OIDC provider. Users in the state file and accounts of other login providers stay out of reach.

Usernames from the provider can have 2 to 128 characters. Allowed characters are letters, digits, `.`, `_`, `-` and `@`.

| Provider action | Effect in Gradient |
|---|---|
| Add a user | A new passwordless account, claimed on the first OIDC sign-in |
| Add to a group | Member of the team with that `scim_group` |
| Remove from a group | Team membership removed |
| Deactivate or delete | Sign-in requests fail and history records stay intact. Gradient can also delete accounts that SCIM created with `scim.hardDelete = true`. Projects, caches and tasks that the person created stay without a creator. The account stays deactivated after a failed deletion. |

## Verify Deployment

- The provider button appears on the login page.
- A successful sign-in lands on the dashboard.
- The new user shows up on the `acme-eng` team page with the **Group** badge.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `An account already exists with this username or email` | A password account already holds that name or email. Delete the account, rename it, or sign in with the password instead |
| `The username is taken` in the server log | The provider did not send `email_verified = true` for the address, or a password account already has that username. Fix the claim at the provider, or rename the password account |
| `Refused to link an external sign-in` in the server log | Superusers and users of the state file need the issuer and subject from that log line in [`sign_in_identities`](../reference/state.md) |
| No team after sign-in | The `groups` scope is missing from the request, or the group name does not match the team's `oidc_group`. The server log has a warning for a missing `groups` claim |
| `account is deactivated` | SCIM deactivated this account at the provider |
| SCIM calls return `404` for a group | No team lists that group as its `scim_group` |

## Next Steps

- [Teams](../concepts/teams.md) - grants, roles and team workers
- [Declarative State](../concepts/declarative-state.md) - teams, projects and members as NixOS options
- [Configuration](../reference/configuration.md#oidc) - all OIDC and SCIM options
