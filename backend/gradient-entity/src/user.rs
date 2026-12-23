/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::UserId;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize,
)]
#[sea_orm(rs_type = "i16", db_type = "SmallInteger")]
#[serde(rename_all = "snake_case")]
pub enum AccountOrigin {
    #[default]
    #[sea_orm(num_value = 0)]
    PublicRegistration,
    #[sea_orm(num_value = 1)]
    DeclaredInStateFile,
    #[sea_orm(num_value = 2)]
    ScimProvisionedByIdentityProvider,
    #[sea_orm(num_value = 3)]
    CreatedOnFirstSignInWithExternalLoginProvider,
}

#[derive(Clone, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "user")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: UserId,
    #[sea_orm(unique, indexed)]
    pub username: String,
    pub name: String,
    pub email: String,
    pub password: Option<String>,
    pub last_login_at: NaiveDateTime,
    pub created_at: NaiveDateTime,
    pub email_verified: bool,
    pub email_verification_token: Option<String>,
    pub email_verification_token_expires: Option<NaiveDateTime>,
    pub pending_email: Option<String>,
    pub password_reset_token_hash: Option<String>,
    pub password_reset_token_expires_at: Option<NaiveDateTime>,
    pub managed: bool,
    pub superuser: bool,
    pub active: bool,
    #[sea_orm(unique, indexed)]
    pub scim_external_id: Option<String>,
    pub last_seen_version: Option<String>,
    pub last_opened_yearly_recap_year: Option<i32>,
    pub account_origin: AccountOrigin,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("name", &self.name)
            .field("email", &self.email)
            .field("password", &"[redacted]")
            .field("created_at", &self.created_at)
            .field("account_origin", &self.account_origin)
            .finish()
    }
}

impl ActiveModelBehavior for ActiveModel {}
