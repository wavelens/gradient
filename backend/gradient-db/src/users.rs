/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::{Duration, NaiveDateTime};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::{Expr, ExprTrait, Func, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, DbErr, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, QueryTrait, Select, TransactionSession, TransactionTrait,
};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

pub async fn by_username<C: ConnectionTrait>(
    db: &C,
    username: &str,
) -> Result<Option<MUser>, DbErr> {
    EUser::find()
        .filter(username_equals_ignoring_case_sql_filter(username))
        .one(db)
        .await
}

pub async fn find_user_for_password_login<C: ConnectionTrait>(
    db: &C,
    login_name: &str,
) -> Result<Option<MUser>, DbErr> {
    if login_name.contains('@') {
        by_email(db, login_name).await
    } else {
        by_username(db, login_name).await
    }
}

fn username_equals_ignoring_case_sql_filter(username: &str) -> SimpleExpr {
    Expr::expr(Func::lower(Expr::col((EUser::default(), CUser::Username))))
        .eq(username.to_lowercase())
}

fn email_equals_ignoring_case_sql_filter(email: &str) -> SimpleExpr {
    Expr::expr(Func::lower(Expr::col((EUser::default(), CUser::Email)))).eq(email.to_lowercase())
}

pub async fn by_email<C: ConnectionTrait>(db: &C, email: &str) -> Result<Option<MUser>, DbErr> {
    EUser::find()
        .filter(email_equals_ignoring_case_sql_filter(email))
        .one(db)
        .await
}

pub use self::by_email as by_email_ignoring_case;

pub(crate) async fn active_with_confirmed_email<C: ConnectionTrait>(
    db: &C,
    emails: &[String],
) -> Result<Vec<MUser>, DbErr> {
    EUser::find()
        .filter(
            Expr::expr(Func::lower(Expr::col((EUser::default(), CUser::Email))))
                .is_in(emails.iter().map(|email| email.to_lowercase())),
        )
        .filter(CUser::EmailVerified.eq(true))
        .filter(CUser::Active.eq(true))
        .all(db)
        .await
}

pub async fn by_email_verification_token<C: ConnectionTrait>(
    db: &C,
    token: &str,
) -> Result<Option<MUser>, DbErr> {
    EUser::find()
        .filter(CUser::EmailVerificationToken.eq(token))
        .one(db)
        .await
}

pub async fn search_by_username<C: ConnectionTrait>(
    db: &C,
    text: &str,
    include_inactive: bool,
    limit: u64,
) -> Result<Vec<MUser>, DbErr> {
    use sea_orm::sea_query::extension::postgres::PgExpr;

    let mut query = EUser::find().filter(PgExpr::ilike(
        Expr::col(CUser::Username),
        crate::dashboard::ilike_contains(text),
    ));
    if !include_inactive {
        query = query.filter(CUser::Active.eq(true));
    }
    query
        .order_by_asc(CUser::Username)
        .limit(limit)
        .all(db)
        .await
}

pub async fn search_by_exact_match<C: ConnectionTrait>(
    db: &C,
    text: &str,
) -> Result<Vec<MUser>, DbErr> {
    EUser::find()
        .filter(CUser::Active.eq(true))
        .filter(
            Condition::any()
                .add(username_equals_ignoring_case_sql_filter(text))
                .add(email_equals_ignoring_case_sql_filter(text)),
        )
        .order_by_asc(CUser::Username)
        .all(db)
        .await
}

pub fn clear_email_tokens(user: &mut AUser) {
    user.pending_email = Set(None);
    user.email_verification_token = Set(None);
    user.email_verification_token_expires = Set(None);
    user.password_reset_token_hash = Set(None);
    user.password_reset_token_expires_at = Set(None);
}

pub async fn mark_email_verified<C: ConnectionTrait>(db: &C, user: MUser) -> Result<MUser, DbErr> {
    let pending_email = user.pending_email.clone();
    let mut active = user.into_active_model();
    if let Some(email) = pending_email {
        active.email = Set(email);
    }
    active.email_verified = Set(true);
    clear_email_tokens(&mut active);
    active.update(db).await
}

pub const PASSWORD_RESET_TOKEN_LIFETIME: Duration = Duration::hours(1);
const PASSWORD_RESET_MAIL_INTERVAL: Duration = Duration::minutes(5);

pub async fn store_reset_token<C: ConnectionTrait>(
    db: &C,
    user: UserId,
    token_hash: String,
    now: NaiveDateTime,
) -> Result<bool, DbErr> {
    let expires_at = now + PASSWORD_RESET_TOKEN_LIFETIME;
    let stored =
        EUser::update_many()
            .col_expr(CUser::PasswordResetTokenHash, Expr::value(token_hash))
            .col_expr(CUser::PasswordResetTokenExpiresAt, Expr::value(expires_at))
            .filter(CUser::Id.eq(user))
            .filter(CUser::PasswordResetTokenExpiresAt.is_null().or(
                CUser::PasswordResetTokenExpiresAt.lte(expires_at - PASSWORD_RESET_MAIL_INTERVAL),
            ))
            .exec(db)
            .await?;
    Ok(stored.rows_affected > 0)
}

pub async fn find_active_user_by_reset_token_hash_for_update<C: ConnectionTrait>(
    db: &C,
    token_hash: &str,
    now: NaiveDateTime,
) -> Result<Option<MUser>, DbErr> {
    EUser::find()
        .filter(CUser::PasswordResetTokenHash.eq(token_hash))
        .filter(CUser::PasswordResetTokenExpiresAt.gt(now))
        .filter(CUser::Active.eq(true))
        .lock_exclusive()
        .one(db)
        .await
}

pub async fn set_password_hash<C: ConnectionTrait>(
    db: &C,
    user: UserId,
    password_hash: String,
    kept_session: Option<SessionId>,
) -> Result<(), DbErr> {
    AUser {
        id: Set(user),
        password: Set(Some(password_hash)),
        password_reset_token_hash: Set(None),
        password_reset_token_expires_at: Set(None),
        ..Default::default()
    }
    .update(db)
    .await?;
    EUser::update_many()
        .set(AUser {
            pending_email: Set(None),
            email_verification_token: Set(None),
            email_verification_token_expires: Set(None),
            ..Default::default()
        })
        .filter(CUser::Id.eq(user))
        .filter(CUser::PendingEmail.is_not_null())
        .exec(db)
        .await?;
    let mut ended_sessions = ESession::delete_many().filter(CSession::UserId.eq(user));
    if let Some(kept_session) = kept_session {
        ended_sessions = ended_sessions.filter(CSession::Id.ne(kept_session));
    }
    ended_sessions.exec(db).await?;
    Ok(())
}

pub async fn set_email_verification_token<C: ConnectionTrait>(
    db: &C,
    user: MUser,
    token: String,
    expires_at: NaiveDateTime,
) -> Result<MUser, DbErr> {
    let mut active = user.into_active_model();
    active.email_verification_token = Set(Some(token));
    active.email_verification_token_expires = Set(Some(expires_at));
    active.update(db).await
}

pub async fn stamp_last_login<C: ConnectionTrait>(
    db: &C,
    user: MUser,
    at: NaiveDateTime,
) -> Result<MUser, DbErr> {
    let mut active = user.into_active_model();
    active.last_login_at = Set(at);
    active.update(db).await
}

pub async fn with_ids<C: ConnectionTrait>(db: &C, ids: &[UserId]) -> Result<Vec<MUser>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        EUser::find().filter(CUser::Id.is_in(chunk)).all(db).await
    })
    .await
}

pub async fn usernames_by_id<C: ConnectionTrait>(
    db: &C,
    users: impl IntoIterator<Item = Option<UserId>>,
) -> Result<HashMap<UserId, String>, DbErr> {
    let ids: Vec<UserId> = users
        .into_iter()
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    Ok(with_ids(db, &ids)
        .await?
        .into_iter()
        .map(|user| (user.id, user.username))
        .collect())
}

pub enum ScimUserFilter {
    Any,
    Username(String),
    ScimExternalId(String),
}

/// SCIM can manage the accounts it created. With OIDC sign-in it can also manage accounts that sign in through that provider.
#[derive(Clone, Debug, Default)]
pub struct ScimAccountAccess {
    pub unmanaged_sign_in_issuers: Option<Vec<String>>,
}

pub(crate) fn scim_account_access_condition(access: &ScimAccountAccess) -> Condition {
    let created_by_scim = CUser::AccountOrigin.eq(AccountOrigin::ScimProvisionedByIdentityProvider);
    let condition = Condition::any().add(created_by_scim);
    let Some(other_issuers) = &access.unmanaged_sign_in_issuers else {
        return condition;
    };
    let users_with_oidc_identity = EUserIdentity::find()
        .select_only()
        .column(CUserIdentity::User)
        .filter(CUserIdentity::Issuer.is_not_in(other_issuers))
        .into_query();
    condition.add(
        Condition::all()
            .add(CUser::AccountOrigin.ne(AccountOrigin::DeclaredInStateFile))
            .add(CUser::Id.in_subquery(users_with_oidc_identity)),
    )
}

fn build_scim_users_select_query(
    access: &ScimAccountAccess,
    filter: &ScimUserFilter,
) -> Select<EUser> {
    let query = EUser::find().filter(scim_account_access_condition(access));
    match filter {
        ScimUserFilter::Any => query,
        ScimUserFilter::Username(username) => {
            query.filter(username_equals_ignoring_case_sql_filter(username))
        }
        ScimUserFilter::ScimExternalId(external_id) => {
            query.filter(CUser::ScimExternalId.eq(external_id.as_str()))
        }
    }
}

pub async fn count_scim_users<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    filter: &ScimUserFilter,
) -> Result<u64, DbErr> {
    build_scim_users_select_query(access, filter)
        .count(db)
        .await
}

pub async fn list_scim_users_page<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    filter: &ScimUserFilter,
    offset: u64,
    limit: u64,
) -> Result<Vec<MUser>, DbErr> {
    build_scim_users_select_query(access, filter)
        .order_by_asc(CUser::Id)
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
}

pub async fn fetch_scim_user_by_id<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    id: UserId,
) -> Result<Option<MUser>, DbErr> {
    build_scim_users_select_query(access, &ScimUserFilter::Any)
        .filter(CUser::Id.eq(id))
        .one(db)
        .await
}

pub struct ValidatedNewUser {
    id: UserId,
    username: String,
    display_name: String,
    email: String,
    origin: AccountOrigin,
    password_hash: Option<String>,
    email_verified: bool,
    pending_email_verification: Option<(String, NaiveDateTime)>,
    superuser: bool,
    active: bool,
    scim_external_id: Option<String>,
}

impl ValidatedNewUser {
    pub fn new(
        origin: AccountOrigin,
        username: &str,
        display_name: &str,
        email: Option<&str>,
    ) -> Result<Self, input::InputError> {
        match origin {
            AccountOrigin::PublicRegistration => input::validate_username(username)?,
            AccountOrigin::DeclaredInStateFile => input::validate_external_username(username)?,
            AccountOrigin::ScimProvisionedByIdentityProvider
            | AccountOrigin::CreatedOnFirstSignInWithExternalLoginProvider => {
                input::validate_external_username(username)?;
                input::reject_reserved_username(username)?;
            }
        }
        input::validate_display_name(display_name)?;
        let email = email.filter(|email| !email.is_empty());
        if let Some(email) = email {
            input::validate_email(email)?;
        }
        Ok(Self {
            id: UserId::now_v7(),
            username: username.to_owned(),
            display_name: display_name.to_owned(),
            email: email.unwrap_or_default().to_owned(),
            origin,
            password_hash: None,
            email_verified: false,
            pending_email_verification: None,
            superuser: false,
            active: true,
            scim_external_id: None,
        })
    }

    pub fn with_password_hash(mut self, password_hash: Option<String>) -> Self {
        self.password_hash = password_hash;
        self
    }

    pub fn with_email_verified(mut self, email_verified: bool) -> Self {
        self.email_verified = email_verified;
        self
    }

    pub fn with_pending_email_verification_token_and_expiry(
        mut self,
        token: String,
        expires_at: NaiveDateTime,
    ) -> Self {
        self.email_verified = false;
        self.pending_email_verification = Some((token, expires_at));
        self
    }

    pub fn with_superuser_flag(mut self, superuser: bool) -> Self {
        self.superuser = superuser;
        self
    }

    pub fn with_scim_external_id(mut self, external_id: Option<String>) -> Self {
        self.scim_external_id = external_id;
        self
    }

    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn with_database_id(mut self, id: UserId) -> Self {
        self.id = id;
        self
    }
}

pub async fn insert_user_account<C: ConnectionTrait>(
    db: &C,
    new_user: ValidatedNewUser,
) -> Result<MUser, DbErr> {
    let now = gradient_types::now();
    let last_login_at = match new_user.origin {
        AccountOrigin::CreatedOnFirstSignInWithExternalLoginProvider => now,
        _ => *NULL_TIME,
    };
    let (email_verification_token, email_verification_token_expires) =
        new_user.pending_email_verification.unzip();
    MUser {
        id: new_user.id,
        username: new_user.username,
        name: new_user.display_name,
        email: new_user.email,
        password: new_user.password_hash,
        last_login_at,
        created_at: now,
        email_verified: new_user.email_verified,
        email_verification_token,
        email_verification_token_expires,
        pending_email: None,
        password_reset_token_hash: None,
        password_reset_token_expires_at: None,
        managed: matches!(
            new_user.origin,
            AccountOrigin::DeclaredInStateFile | AccountOrigin::ScimProvisionedByIdentityProvider
        ),
        superuser: new_user.superuser,
        active: new_user.active,
        scim_external_id: new_user.scim_external_id,
        last_seen_version: None,
        last_opened_yearly_recap_year: None,
        account_origin: new_user.origin,
    }
    .into_active_model()
    .insert(db)
    .await
}

#[derive(Debug, Clone)]
pub enum VerifiedFactForSessionOrCredentialCreation {
    ExistingSignInSession(SessionId),
    PasswordHashStillEqual(String),
    ExternalLoginLink { issuer: String, subject: String },
}

impl VerifiedFactForSessionOrCredentialCreation {
    async fn still_holds(&self, tx: &DatabaseTransaction, user: &MUser) -> Result<bool, DbErr> {
        if !user.active {
            return Ok(false);
        }
        Ok(match self {
            Self::ExistingSignInSession(session) => ESession::find_by_id(*session)
                .filter(CSession::UserId.eq(user.id))
                .one(tx)
                .await?
                .is_some_and(|session| session.is_usable_at(gradient_types::now())),
            Self::PasswordHashStillEqual(hash) => user.password.as_ref() == Some(hash),
            Self::ExternalLoginLink { issuer, subject } => EUserIdentity::find()
                .filter(CUserIdentity::Issuer.eq(issuer.as_str()))
                .filter(CUserIdentity::Subject.eq(subject.as_str()))
                .filter(CUserIdentity::User.eq(user.id))
                .one(tx)
                .await?
                .is_some(),
        })
    }
}

#[derive(Debug)]
pub enum InsertWithAuthorisingSessionError<E> {
    AuthorisationNoLongerHoldsUnderUserRowLock,
    Database(DbErr),
    InsertClosureError(E),
}

impl<E> From<DbErr> for InsertWithAuthorisingSessionError<E> {
    fn from(error: DbErr) -> Self {
        Self::Database(error)
    }
}

pub async fn insert_credential_after_locking_user_row_and_rechecking_authorisation<T, E, F>(
    db: &DatabaseConnection,
    user: UserId,
    fact: VerifiedFactForSessionOrCredentialCreation,
    insert: F,
) -> Result<T, InsertWithAuthorisingSessionError<E>>
where
    F: for<'tx> FnOnce(
        &'tx DatabaseTransaction,
    ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let tx = db.begin().await?;
    let still_holds = match lock_user_row_for_update(&tx, user).await? {
        Some(user_row) => fact.still_holds(&tx, &user_row).await?,
        None => false,
    };
    if !still_holds {
        tx.rollback().await?;
        return Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock);
    }
    match insert(&tx).await {
        Ok(inserted) => {
            tx.commit().await?;
            Ok(inserted)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(InsertWithAuthorisingSessionError::InsertClosureError(error))
        }
    }
}

pub async fn lock_user_row_for_update<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Option<MUser>, DbErr> {
    EUser::find_by_id(user).lock_exclusive().one(db).await
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemovedCounts {
    pub sessions: u64,
    pub keys: u64,
}

pub async fn delete_user_credentials<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<RemovedCounts, DbErr> {
    let sessions = ESession::delete_many()
        .filter(CSession::UserId.eq(user))
        .exec(db)
        .await?
        .rows_affected;
    let api_keys = EApi::delete_many()
        .filter(CApi::OwnedBy.eq(user))
        .filter(CApi::Managed.eq(false))
        .exec(db)
        .await?
        .rows_affected;
    let ssh_keys = ESshKey::delete_many()
        .filter(CSshKey::OwnedBy.eq(user))
        .exec(db)
        .await?
        .rows_affected;
    crate::exec_jobs::tokens::revoke_of_evaluations_started_by_user(db, user).await?;
    Ok(RemovedCounts {
        sessions,
        keys: api_keys + ssh_keys,
    })
}

pub async fn update_user_and_delete_credentials_when_inactive<C>(
    db: &C,
    user: AUser,
) -> Result<MUser, DbErr>
where
    C: ConnectionTrait + TransactionTrait,
{
    let tx = db.begin().await?;
    let user = user.update(&tx).await?;
    if !user.active {
        delete_user_credentials(&tx, user.id).await?;
    }
    tx.commit().await?;
    Ok(user)
}

pub async fn revoke_previous_account_holder_access<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<(), DbErr> {
    lock_user_row_for_update(db, user).await?;
    ETeamUser::delete_many()
        .filter(CTeamUser::User.eq(user))
        .filter(CTeamUser::Source.eq(TeamMemberSource::SignInGroupSync))
        .exec(db)
        .await?;
    EUser::update_many()
        .col_expr(CUser::Password, Expr::value(Option::<String>::None))
        .col_expr(
            CUser::EmailVerificationToken,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            CUser::EmailVerificationTokenExpires,
            Expr::value(Option::<chrono::NaiveDateTime>::None),
        )
        .col_expr(CUser::PendingEmail, Expr::value(Option::<String>::None))
        .col_expr(
            CUser::PasswordResetTokenHash,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            CUser::PasswordResetTokenExpiresAt,
            Expr::value(Option::<chrono::NaiveDateTime>::None),
        )
        .filter(CUser::Id.eq(user))
        .exec(db)
        .await?;
    delete_user_credentials(db, user).await?;
    Ok(())
}

pub async fn delete_account_identity_links_and_clear_scim_external_id<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<(), DbErr> {
    EUserIdentity::delete_many()
        .filter(CUserIdentity::User.eq(user))
        .exec(db)
        .await?;
    ETeamUser::delete_many()
        .filter(CTeamUser::User.eq(user))
        .filter(CTeamUser::Source.eq(TeamMemberSource::ScimGroup))
        .exec(db)
        .await?;
    EUser::update_many()
        .col_expr(CUser::ScimExternalId, Expr::value(Option::<String>::None))
        .filter(CUser::Id.eq(user))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn delete_unverified_never_signed_in_account<C: ConnectionTrait>(
    db: &C,
    account: UserId,
) -> Result<bool, DbErr> {
    let deleted = EUser::delete_many()
        .filter(CUser::Id.eq(account))
        .filter(CUser::AccountOrigin.eq(AccountOrigin::PublicRegistration))
        .filter(CUser::EmailVerified.eq(false))
        .filter(CUser::LastLoginAt.eq(*NULL_TIME))
        .exec(db)
        .await?;
    Ok(deleted.rows_affected > 0)
}

pub async fn release_unverified_email<C: ConnectionTrait>(
    db: &C,
    holder: &MUser,
) -> Result<(), DbErr> {
    if delete_unverified_never_signed_in_account(db, holder.id).await? {
        tracing::warn!(
            username = %holder.username,
            account_id = %holder.id,
            "Deleted an unverified registration that nobody signed in to. The verified owner of its email address needs the address."
        );
        return Ok(());
    }
    clear_user_email(db, holder.id).await?;
    tracing::warn!(
        username = %holder.username,
        account_id = %holder.id,
        "Removed the email address from this account. The account never verified the address, and another user is the verified owner."
    );
    Ok(())
}

pub async fn clear_user_email<C: ConnectionTrait>(db: &C, user: UserId) -> Result<(), DbErr> {
    let mut account = AUser {
        id: Set(user),
        email: Set(String::new()),
        ..Default::default()
    };
    clear_email_tokens(&mut account);
    account.update(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_real_db_user_lookups_by_email_ignoring_case_password_login_routing_by_at_sign_and_username_search_escaping_wildcards_and_ordering()
     {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (username, email) in [
            ("alice", "Alice@Example.com"),
            ("bob", "bob@example.com"),
            ("x@y", "other@example.com"),
            ("robert", "bob"),
            ("zz-A_B%", "z@example.com"),
            ("a_b%first", "f@example.com"),
            ("a_bx", "g@example.com"),
            ("axb%", "h@example.com"),
        ] {
            let account = MUser {
                id: UserId::now_v7(),
                username: username.into(),
                name: username.into(),
                email: email.into(),
                active: true,
                ..Default::default()
            };
            crate::rows::insert::<EUser, _>(&conn, account)
                .await
                .expect("the account is written");
        }
        let username_of = |user: Option<MUser>| user.map(|u| u.username);

        let by_mixed_case = by_email_ignoring_case(&conn, "alice@EXAMPLE.com").await;
        let email_login = find_user_for_password_login(&conn, "x@y").await;
        let email_login_of_other_account =
            find_user_for_password_login(&conn, "other@example.com").await;
        let username_login = find_user_for_password_login(&conn, "bob").await;
        let found = search_by_username(&conn, "a_b%", true, 10).await.unwrap();
        let limited = search_by_username(&conn, "a_b%", true, 1).await.unwrap();

        assert_eq!(
            username_of(by_mixed_case.unwrap()).as_deref(),
            Some("alice")
        );
        assert_eq!(
            username_of(email_login.unwrap()),
            None,
            "a name with an at sign is looked up as an email only"
        );
        assert_eq!(
            username_of(email_login_of_other_account.unwrap()).as_deref(),
            Some("x@y")
        );
        assert_eq!(
            username_of(username_login.unwrap()).as_deref(),
            Some("bob"),
            "a name without an at sign is looked up as a username only"
        );
        assert_eq!(
            found
                .iter()
                .map(|u| u.username.as_str())
                .collect::<Vec<_>>(),
            ["a_b%first", "zz-A_B%"]
        );
        assert_eq!(limited.len(), 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn usernames_differing_only_in_case_are_one_name() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let account = |username: &str, email: &str| MUser {
            id: UserId::now_v7(),
            username: username.into(),
            name: username.into(),
            email: email.into(),
            active: true,
            ..Default::default()
        };
        crate::rows::insert::<EUser, _>(&db.connection(), account("alice", "a@example.com"))
            .await
            .expect("the first account is written");

        let found = by_username(&db.connection(), "ALICE")
            .await
            .expect("the lookup runs")
            .map(|user| user.username);
        let second =
            crate::rows::insert::<EUser, _>(&db.connection(), account("Alice", "b@example.com"))
                .await;

        assert_eq!(found.as_deref(), Some("alice"), "the lookup ignores case");
        assert!(second.is_err(), "the index refuses a case variant");
        db.finish().await;
    }

    #[tokio::test]
    async fn old_server_inserted_user_with_scim_external_id_has_scim_provisioned_account_origin_and_without_has_public_registration()
     {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let (scim, registered) = (UserId::now_v7(), UserId::now_v7());
        db.execute(&format!(
            "INSERT INTO \"user\" (id, username, name, email, last_login_at, created_at, \
             managed, active, scim_external_id) VALUES \
             ('{scim}', 'scim', 'Scim', 'scim@x.io', now(), now(), true, true, 'idp-1'), \
             ('{registered}', 'registered', 'Registered', 'registered@x.io', now(), now(), \
             false, true, NULL);"
        ))
        .await;

        for (id, origin) in [
            (scim, AccountOrigin::ScimProvisionedByIdentityProvider),
            (registered, AccountOrigin::PublicRegistration),
        ] {
            let stored = db.find::<EUser>(id).await.expect("the account exists");
            assert_eq!(stored.account_origin, origin, "{}", stored.username);
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn emails_differing_only_in_case_are_one_account() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let account = |username: &str, email: &str| MUser {
            id: UserId::now_v7(),
            username: username.into(),
            name: username.into(),
            email: email.into(),
            active: true,
            ..Default::default()
        };
        crate::rows::insert::<EUser, _>(&db.connection(), account("alice", "alice@example.com"))
            .await
            .expect("the first account is written");
        crate::rows::insert::<EUser, _>(&db.connection(), account("bob", ""))
            .await
            .expect("an account without email is written");
        crate::rows::insert::<EUser, _>(&db.connection(), account("carol", ""))
            .await
            .expect("a second account without email is written");

        let found = by_email(&db.connection(), "Alice@Example.com")
            .await
            .expect("the lookup runs")
            .map(|user| user.username);
        let found_for_login = find_user_for_password_login(&db.connection(), "ALICE@example.com")
            .await
            .expect("the lookup runs")
            .map(|user| user.username);
        let second = crate::rows::insert::<EUser, _>(
            &db.connection(),
            account("mallory", "Alice@example.COM"),
        )
        .await;

        assert_eq!(found.as_deref(), Some("alice"), "the lookup ignores case");
        assert_eq!(found_for_login.as_deref(), Some("alice"));
        assert!(second.is_err(), "the index refuses a case variant");
        db.finish().await;
    }

    async fn create_account_with_live_and_deleted_session(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> (UserId, SessionId, SessionId) {
        use gradient_fixtures::rows;

        let connection = db.connection();
        let owner = crate::rows::insert::<EUser, _>(&connection, rows::user())
            .await
            .expect("the account is written");
        let live = crate::rows::insert::<ESession, _>(
            &connection,
            rows::live_session(SessionId::now_v7()),
        )
        .await
        .expect("the live session is written");
        let deleted = crate::rows::insert::<ESession, _>(
            &connection,
            rows::live_session(SessionId::now_v7()),
        )
        .await
        .expect("the session to delete is written");
        let deleted_id = deleted.id;
        crate::rows::delete::<ESession, _>(&connection, deleted)
            .await
            .expect("the session is deleted");
        (owner.id, live.id, deleted_id)
    }

    #[tokio::test]
    async fn test_create_api_key_refuses_deleted_authorising_session_and_writes_with_live_session()
    {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let (owner, live, deleted) = create_account_with_live_and_deleted_session(&db).await;
        let api_key = |name: &str| MApi {
            id: ApiId::now_v7(),
            owned_by: Some(owner),
            name: name.into(),
            key: format!("hash-{name}"),
            ..Default::default()
        };

        let refused_key = api_key("refused");
        let refused = insert_credential_after_locking_user_row_and_rechecking_authorisation(
            &connection,
            owner,
            VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(deleted),
            |tx| Box::pin(async move { crate::rows::insert::<EApi, _>(tx, refused_key).await }),
        )
        .await;
        let written_key = api_key("written");
        let written = insert_credential_after_locking_user_row_and_rechecking_authorisation(
            &connection,
            owner,
            VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(live),
            |tx| Box::pin(async move { crate::rows::insert::<EApi, _>(tx, written_key).await }),
        )
        .await;

        assert!(matches!(
            refused,
            Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock)
        ));
        assert_eq!(written.expect("the key is written").name, "written");
        let names: Vec<String> = db
            .rows::<EApi>()
            .await
            .into_iter()
            .map(|k| k.name)
            .collect();
        assert_eq!(names, ["written"]);
        db.finish().await;
    }

    #[tokio::test]
    async fn add_ssh_key_with_deleted_authorising_session_is_refused_and_writes_no_ssh_key_row() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let (owner, _, deleted) = create_account_with_live_and_deleted_session(&db).await;
        let ssh_key = MSshKey {
            id: SshKeyId::now_v7(),
            owned_by: Some(owner),
            name: "laptop".into(),
            public_key: "ssh-ed25519 AAAA".into(),
            fingerprint: "SHA256:laptop".into(),
            ..Default::default()
        };

        let refused = insert_credential_after_locking_user_row_and_rechecking_authorisation(
            &connection,
            owner,
            VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(deleted),
            |tx| Box::pin(async move { crate::rows::insert::<ESshKey, _>(tx, ssh_key).await }),
        )
        .await;

        assert!(matches!(
            refused,
            Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock)
        ));
        assert!(db.rows::<ESshKey>().await.is_empty());
        db.finish().await;
    }

    async fn insert_session_authorised_by(
        connection: &DatabaseConnection,
        owner: UserId,
        fact: VerifiedFactForSessionOrCredentialCreation,
    ) -> Result<MSession, InsertWithAuthorisingSessionError<DbErr>> {
        let session = gradient_fixtures::rows::live_session(SessionId::now_v7());
        insert_credential_after_locking_user_row_and_rechecking_authorisation(
            connection,
            owner,
            fact,
            |tx| Box::pin(async move { crate::rows::insert::<ESession, _>(tx, session).await }),
        )
        .await
    }

    #[tokio::test]
    async fn session_insert_with_verified_password_hash_writes_only_when_stored_hash_matches() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let owner = crate::rows::insert::<EUser, _>(&connection, gradient_fixtures::rows::user())
            .await
            .expect("the account is written");
        let verified_hash = owner.password.clone().expect("the account has a password");

        let written = insert_session_authorised_by(
            &connection,
            owner.id,
            VerifiedFactForSessionOrCredentialCreation::PasswordHashStillEqual(
                verified_hash.clone(),
            ),
        )
        .await;
        EUser::update_many()
            .col_expr(CUser::Password, Expr::value("hash-of-the-new-holder"))
            .filter(CUser::Id.eq(owner.id))
            .exec(&connection)
            .await
            .expect("the password is replaced");
        let refused = insert_session_authorised_by(
            &connection,
            owner.id,
            VerifiedFactForSessionOrCredentialCreation::PasswordHashStillEqual(verified_hash),
        )
        .await;

        let written = written.expect("the session is written");
        assert!(matches!(
            refused,
            Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock)
        ));
        let sessions: Vec<SessionId> = db.rows::<ESession>().await.iter().map(|s| s.id).collect();
        assert_eq!(sessions, [written.id]);
        db.finish().await;
    }

    #[tokio::test]
    async fn session_insert_is_refused_when_identity_link_is_deleted() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let owner = crate::rows::insert::<EUser, _>(&connection, gradient_fixtures::rows::user())
            .await
            .expect("the account is written");
        crate::user_identities::insert(&connection, owner.id, "https://idp", "subject-1")
            .await
            .expect("the identity link is written");
        let link = || VerifiedFactForSessionOrCredentialCreation::ExternalLoginLink {
            issuer: "https://idp".into(),
            subject: "subject-1".into(),
        };

        let written = insert_session_authorised_by(&connection, owner.id, link()).await;
        delete_account_identity_links_and_clear_scim_external_id(&connection, owner.id)
            .await
            .expect("the identity link is deleted");
        let refused = insert_session_authorised_by(&connection, owner.id, link()).await;

        let written = written.expect("the session is written");
        assert!(matches!(
            refused,
            Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock)
        ));
        let sessions: Vec<SessionId> = db.rows::<ESession>().await.iter().map(|s| s.id).collect();
        assert_eq!(sessions, [written.id]);
        db.finish().await;
    }

    #[tokio::test]
    async fn credential_insert_with_expired_or_revoked_session_is_refused() {
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let owner = crate::rows::insert::<EUser, _>(&connection, rows::user())
            .await
            .expect("the account is written");
        let now = gradient_types::now();
        let expired = MSession {
            expires_at: now - chrono::Duration::minutes(1),
            ..rows::live_session(SessionId::now_v7())
        };
        let revoked = MSession {
            revoked_at: Some(now),
            ..rows::live_session(SessionId::now_v7())
        };
        let live = rows::live_session(SessionId::now_v7());
        for session in [expired.clone(), revoked.clone(), live.clone()] {
            crate::rows::insert::<ESession, _>(&connection, session)
                .await
                .expect("the session is written");
        }
        let insert_key = |session: SessionId, name: &str| {
            let key = MApi {
                id: ApiId::now_v7(),
                owned_by: Some(owner.id),
                name: name.into(),
                key: format!("hash-{name}"),
                ..Default::default()
            };
            insert_credential_after_locking_user_row_and_rechecking_authorisation(
                &connection,
                owner.id,
                VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(session),
                |tx| Box::pin(async move { crate::rows::insert::<EApi, _>(tx, key).await }),
            )
        };

        let from_expired = insert_key(expired.id, "expired").await;
        let from_revoked = insert_key(revoked.id, "revoked").await;
        let from_live = insert_key(live.id, "live").await;

        for refused in [from_expired, from_revoked] {
            assert!(matches!(
                refused,
                Err(InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock)
            ));
        }
        assert_eq!(from_live.expect("the key is written").name, "live");
        let names: Vec<String> = db
            .rows::<EApi>()
            .await
            .into_iter()
            .map(|k| k.name)
            .collect();
        assert_eq!(names, ["live"]);
        db.finish().await;
    }

    #[tokio::test]
    async fn revoke_previous_account_holder_clears_email_verification() {
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let account = MUser {
            email_verification_token: Some("token".into()),
            email_verification_token_expires: Some(gradient_types::now()),
            ..rows::user()
        };
        let account = crate::rows::insert::<EUser, _>(&connection, account)
            .await
            .unwrap();

        revoke_previous_account_holder_access(&connection, account.id)
            .await
            .unwrap();

        let account = db.find::<EUser>(account.id).await.unwrap();
        assert_eq!(account.email_verification_token, None);
        assert_eq!(account.email_verification_token_expires, None);
        db.finish().await;
    }

    #[tokio::test]
    async fn delete_user_keeps_created_rows() {
        use gradient_fixtures::ids::user_id;
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        crate::rows::insert::<EUser, _>(&connection, rows::user())
            .await
            .expect("the creator is written");
        crate::rows::insert::<EProject, _>(&connection, rows::project())
            .await
            .expect("the project is written");
        crate::rows::insert::<ETask, _>(&connection, rows::task())
            .await
            .expect("the task is written");
        crate::rows::insert::<ECache, _>(&connection, rows::cache())
            .await
            .expect("the cache is written");
        crate::rows::insert::<EWebhook, _>(
            &connection,
            MWebhook {
                id: WebhookId::now_v7(),
                scope: gradient_entity::webhook::WebhookScope::Instance,
                name: "all".into(),
                url: "https://example.com/hook".into(),
                events: serde_json::json!([]),
                created_by: Some(user_id()),
                ..Default::default()
            },
        )
        .await
        .expect("the webhook is written");
        crate::rows::insert::<EGitHostConnection, _>(
            &connection,
            MGitHostConnection {
                id: GitHostConnectionId::now_v7(),
                name: "github".into(),
                created_by: Some(user_id()),
                ..Default::default()
            },
        )
        .await
        .expect("the connection is written");

        EUser::delete_by_id(user_id())
            .exec(&connection)
            .await
            .expect("the creator is deleted");

        assert_eq!(db.rows::<EProject>().await[0].created_by, None);
        assert_eq!(db.rows::<ETask>().await[0].created_by, None);
        assert_eq!(db.rows::<ECache>().await[0].created_by, None);
        assert_eq!(db.rows::<EWebhook>().await[0].created_by, None);
        assert_eq!(db.rows::<EGitHostConnection>().await[0].created_by, None);
        db.finish().await;
    }

    #[tokio::test]
    async fn deleting_project_removes_custom_roles_and_member_rows_using_them() {
        use gradient_fixtures::ids::project_id;
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let member = MUser {
            id: UserId::now_v7(),
            username: "member".into(),
            email: "member@example.com".into(),
            ..rows::user()
        };
        let role = gradient_entity::role::Model {
            id: RoleId::now_v7(),
            name: "Reviewer".into(),
            project: Some(project_id()),
            permission: 1,
            managed: false,
        };
        crate::rows::insert::<EUser, _>(&connection, rows::user())
            .await
            .expect("the creator is written");
        crate::rows::insert::<EUser, _>(&connection, member.clone())
            .await
            .expect("the member is written");
        crate::rows::insert::<EProject, _>(&connection, rows::project())
            .await
            .expect("the project is written");
        crate::rows::insert::<gradient_entity::role::Entity, _>(&connection, role.clone())
            .await
            .expect("the role is written");
        crate::rows::insert::<gradient_entity::project_user::Entity, _>(
            &connection,
            gradient_entity::project_user::Model {
                user: member.id,
                ..rows::project_member(role.id)
            },
        )
        .await
        .expect("the membership is written");

        EProject::delete_by_id(project_id())
            .exec(&connection)
            .await
            .expect("the project with members deletes");

        assert!(
            db.find::<gradient_entity::role::Entity>(role.id)
                .await
                .is_none()
        );
        assert!(
            db.rows::<gradient_entity::project_user::Entity>()
                .await
                .is_empty()
        );
        db.finish().await;
    }
}
