/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::DynError;
use super::super::StateApplicator;
use super::super::{StateFileManagedUserIdsByUsername, parse_password_phc, read_credential};
use crate::config::*;
use gradient_db::access::delete_user_memberships_and_pending_invitations_skipping_configured_rows;
use gradient_db::user_identities;
use gradient_db::users::{
    ValidatedNewUser, by_email, by_username, clear_email_tokens, clear_user_email,
    delete_unverified_never_signed_in_account, delete_user_credentials, release_unverified_email,
};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use std::collections::{HashMap, HashSet};

struct DeclaredUserAccounts<'u> {
    state_user: &'u StateUser,
    account: Option<MUser>,
    username_holder: Option<MUser>,
    email_holder: Option<MUser>,
}

impl<'a> StateApplicator<'a> {
    pub(crate) async fn apply_users(
        &self,
        state_users: &HashMap<String, StateUser>,
    ) -> Result<StateFileManagedUserIdsByUsername, DynError> {
        let users = self
            .load_declared_users_with_matching_accounts(state_users)
            .await?;
        let can_take_username = users_can_take_values(
            &users,
            |user| user.username_holder.as_ref(),
            |holder| {
                is_unowned_state_account(holder) || is_public_unverified_never_signed_in(holder)
            },
        );
        let can_take_email = users_can_take_values(
            &users,
            |user| user.email_holder.as_ref(),
            |holder| {
                is_unowned_state_account(holder) || email_unverified_outside_state_file(holder)
            },
        );
        let users: Vec<_> = users
            .into_iter()
            .zip(can_take_username.into_iter().zip(can_take_email))
            .collect();

        for (user, (can_take_username, can_take_email)) in &users {
            if !can_take_username || !can_take_email {
                log_user_conflicts(user);
            }
        }

        for (user, (can_take_username, can_take_email)) in &users {
            if user.account.is_none() && !(*can_take_username && *can_take_email) {
                continue;
            }
            if let Some(holder) = user.username_holder.as_ref().filter(|_| *can_take_username) {
                self.take_username(holder).await?;
            }
            if let Some(holder) = user.email_holder.as_ref().filter(|_| *can_take_email) {
                self.take_email(holder).await?;
            }
        }

        let mut account_ids = Vec::with_capacity(users.len());
        for (user, (can_take_username, can_take_email)) in users {
            let state_user = user.state_user;
            let account_id = match user.account {
                Some(account) => {
                    self.update_account_if_free(
                        state_user,
                        account,
                        can_take_username,
                        can_take_email,
                    )
                    .await?
                }
                None if can_take_username && can_take_email => {
                    self.create_account(state_user).await?
                }
                None => continue,
            };
            account_ids.push((state_user.username.clone(), account_id));
        }
        Ok(account_ids.into_iter().collect())
    }

    async fn load_declared_users_with_matching_accounts<'u>(
        &self,
        state_users: &'u HashMap<String, StateUser>,
    ) -> Result<Vec<DeclaredUserAccounts<'u>>, DynError> {
        let mut linked_ids = HashSet::new();
        for state_user in state_users.values() {
            linked_ids.extend(parse_existing_account_id(state_user)?);
        }

        let mut users = Vec::with_capacity(state_users.len());
        for state_user in state_users.values() {
            let username_holder = by_username(self.db, &state_user.username).await?;
            let email_holder = by_email(self.db, &state_user.email).await?;
            let linked_account = match parse_existing_account_id(state_user)? {
                Some(id) => EUser::find_by_id(id).one(self.db).await?,
                None => None,
            };
            let account = linked_account.or_else(|| {
                username_holder.clone().filter(|holder| {
                    holder.account_origin == AccountOrigin::DeclaredInStateFile
                        && !linked_ids.contains(&holder.id)
                })
            });
            users.push(DeclaredUserAccounts {
                state_user,
                account,
                username_holder,
                email_holder,
            });
        }

        let mut owned_ids: HashSet<UserId> = linked_ids;
        owned_ids.extend(
            users
                .iter()
                .filter_map(|user| Some(user.account.as_ref()?.id)),
        );
        for user in &mut users {
            if user.account.is_none() {
                user.account = user.email_holder.clone().filter(|holder| {
                    is_unowned_state_account(holder) && !owned_ids.contains(&holder.id)
                });
            }
            let account_id = user.account.as_ref().map(|account| account.id);
            let is_other = |holder: &MUser| Some(holder.id) != account_id;
            user.username_holder = user.username_holder.take().filter(is_other);
            user.email_holder = user.email_holder.take().filter(is_other);
        }
        Ok(users)
    }

    async fn take_username(&self, holder: &MUser) -> Result<(), DynError> {
        if is_public_unverified_never_signed_in(holder) {
            return self.delete_unverified_registration(holder).await;
        }
        AUser {
            id: Set(holder.id),
            username: Set(UserId::now_v7().to_string()),
            ..Default::default()
        }
        .update(self.db)
        .await?;
        Ok(())
    }

    async fn take_email(&self, holder: &MUser) -> Result<(), DynError> {
        if email_unverified_outside_state_file(holder) {
            release_unverified_email(self.db, holder).await?;
        } else {
            clear_user_email(self.db, holder.id).await?;
        }
        Ok(())
    }

    async fn delete_unverified_registration(&self, registration: &MUser) -> Result<(), DynError> {
        if delete_unverified_never_signed_in_account(self.db, registration.id).await? {
            tracing::warn!(
                username = %registration.username,
                account_id = %registration.id,
                "Removed the unverified registration that blocked the declared user. Nobody ever verified the registered email address and nobody signed in to that account."
            );
        }
        Ok(())
    }

    async fn update_account_if_free(
        &self,
        state_user: &StateUser,
        existing: MUser,
        can_take_username: bool,
        can_take_email: bool,
    ) -> Result<UserId, DynError> {
        let password_hash = self.read_password_file(state_user)?;
        if parse_existing_account_id(state_user)?.is_some_and(|id| id != existing.id) {
            tracing::error!(
                username = %state_user.username,
                account_id = %existing.id,
                "The existing_account_id of a declared user points to an id that no account has. The user keeps the current account. Fix the id, or remove existing_account_id from the state file."
            );
        }
        if existing.account_origin != AccountOrigin::DeclaredInStateFile {
            gradient_db::users::revoke_previous_account_holder_access(self.db, existing.id).await?;
            gradient_db::users::delete_account_identity_links_and_clear_scim_external_id(
                self.db,
                existing.id,
            )
            .await?;
            delete_user_memberships_and_pending_invitations_skipping_configured_rows(
                self.db,
                existing.id,
            )
            .await?;
            tracing::warn!(
                username = %state_user.username,
                account_id = %existing.id,
                previous_origin = ?existing.account_origin,
                "A user in the state file took over an account from another origin. The cleanup deleted the password, sessions, API keys, external ID links, SCIM external ID, memberships and invitations of that account."
            );
        } else if existing.password != password_hash {
            delete_user_credentials(self.db, existing.id).await?;
        }
        let email_changes = existing.email != state_user.email;
        let mut user: AUser = existing.into();
        if can_take_username {
            user.username = Set(state_user.username.clone());
        }
        if can_take_email {
            user.email = Set(state_user.email.clone());
            user.email_verified = Set(state_user.email_verified);
            if email_changes {
                clear_email_tokens(&mut user);
            }
        }
        user.account_origin = Set(AccountOrigin::DeclaredInStateFile);
        user.name = Set(state_user.name.clone());
        user.password = Set(password_hash);
        user.superuser = Set(state_user.superuser);
        user.managed = Set(true);
        user.active = Set(true);
        let account = user.update(self.db).await?;
        self.set_external_sign_in_links(state_user, account.id)
            .await?;
        tracing::info!(username = %state_user.username, "Updated managed user");
        Ok(account.id)
    }

    async fn create_account(&self, state_user: &StateUser) -> Result<UserId, DynError> {
        let password_hash = self.read_password_file(state_user)?;
        let new_user = ValidatedNewUser::new(
            AccountOrigin::DeclaredInStateFile,
            &state_user.username,
            &state_user.name,
            Some(&state_user.email),
        )
        .map_err(|error| {
            format!(
                "User {} declared in the declarative state is invalid: {error}",
                state_user.username
            )
        })?
        .with_password_hash(password_hash)
        .with_email_verified(state_user.email_verified)
        .with_superuser_flag(state_user.superuser);
        let new_user = match parse_existing_account_id(state_user)? {
            Some(id) => new_user.with_database_id(id),
            None => new_user,
        };
        let account = gradient_db::users::insert_user_account(self.db, new_user).await?;
        self.set_external_sign_in_links(state_user, account.id)
            .await?;
        tracing::info!(username = %state_user.username, "Created managed user");
        Ok(account.id)
    }

    async fn set_external_sign_in_links(
        &self,
        state_user: &StateUser,
        account: UserId,
    ) -> Result<(), DynError> {
        for ExternalIdentity { issuer, subject } in &state_user.sign_in_identities {
            match user_identities::user_by_identity(self.db, issuer, subject).await? {
                Some(linked) if linked.id == account => continue,
                Some(linked) => {
                    tracing::error!(
                        username = %state_user.username,
                        linked_account_id = %linked.id,
                        issuer,
                        "This sign-in ID of the declared user belongs to another account. The server skipped linking. Set existing_account_id to take over that account, or delete the account."
                    );
                    continue;
                }
                None => {}
            }
            if user_identities::delete(self.db, account, issuer).await? > 0 {
                delete_user_credentials(self.db, account).await?;
            }
            user_identities::insert(self.db, account, issuer, subject).await?;
        }
        Ok(())
    }

    /// An unset `password_file` is storing `None` for an OIDC-only user. The OIDC login flow
    /// is then accepting the account instead of rejecting it as a password account.
    fn read_password_file(&self, state_user: &StateUser) -> Result<Option<String>, DynError> {
        if state_user.password_file.is_none() {
            return Ok(None);
        }
        let (contents, path) = read_credential(
            self.credentials_dir,
            "user",
            &state_user.username,
            "password",
            "password file",
        )?;
        Ok(Some(parse_password_phc(&contents, &path)?))
    }
}

fn users_can_take_values(
    users: &[DeclaredUserAccounts],
    holder_of: impl for<'h> Fn(&'h DeclaredUserAccounts) -> Option<&'h MUser>,
    can_give_up: impl Fn(&MUser) -> bool,
) -> Vec<bool> {
    let owners: HashMap<UserId, usize> = users
        .iter()
        .enumerate()
        .filter_map(|(owner, user)| Some((user.account.as_ref()?.id, owner)))
        .collect();
    let mut can_take = vec![true; users.len()];
    while let Some(blocked) = users.iter().enumerate().position(|(at, user)| {
        can_take[at]
            && holder_of(user).is_some_and(|holder| match owners.get(&holder.id) {
                Some(&owner) => !can_take[owner],
                None => !can_give_up(holder),
            })
    }) {
        can_take[blocked] = false;
    }
    can_take
}

fn log_user_conflicts(user: &DeclaredUserAccounts) {
    let username = &user.state_user.username;
    let username_holder_id = user.username_holder.as_ref().map(|holder| holder.id);
    let email_holder_id = user.email_holder.as_ref().map(|holder| holder.id);
    match &user.account {
        Some(account) => tracing::error!(
            %username,
            account_id = %account.id,
            ?username_holder_id,
            ?email_holder_id,
            "Another account already registered this username or email address. The declared user can keep the previous value of that field. All other fields receive the declared values. Rename or delete the other account."
        ),
        None => tracing::error!(
            %username,
            ?username_holder_id,
            ?email_holder_id,
            "Skip the state user. There is an account from another origin with the same username or email. Rename or delete that account. Or set existing_account_id on the declared user to link it to that account. That link deletes the password, sessions, API keys and external ID links of the account."
        ),
    }
}

fn parse_existing_account_id(state_user: &StateUser) -> Result<Option<UserId>, DynError> {
    state_user
        .existing_account_id
        .as_deref()
        .map(|raw| {
            raw.trim().parse::<UserId>().map_err(|e| {
                format!(
                    "Invalid existing_account_id '{raw}' for user '{}': {e}",
                    state_user.username
                )
                .into()
            })
        })
        .transpose()
}

fn is_unowned_state_account(account: &MUser) -> bool {
    account.account_origin == AccountOrigin::DeclaredInStateFile
        && (account.managed || !account.active)
}

fn email_unverified_outside_state_file(account: &MUser) -> bool {
    account.account_origin != AccountOrigin::DeclaredInStateFile && !account.email_verified
}

fn is_public_unverified_never_signed_in(account: &MUser) -> bool {
    account.account_origin == AccountOrigin::PublicRegistration
        && !account.email_verified
        && account.last_login_at == *NULL_TIME
}
