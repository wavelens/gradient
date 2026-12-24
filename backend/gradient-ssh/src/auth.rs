/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::gateway_user::parse_login;
use crate::session::{ProjectAccess, Session, SessionIdentity, SessionOwner, SshHandles};
use crate::store::SshBackend;
use gradient_db::lookup::by_id;
use gradient_db::projects::can_start_project_work;
use gradient_types::permissions::{Permission, PermissionMask, mask_from, mask_grants};
use gradient_types::*;
use russh::keys::{HashAlg, PublicKey};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
#[error("unknown key or project")]
pub struct Rejected;

pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

pub async fn authorize(
    handles: &SshHandles,
    login: &str,
    fingerprint: &str,
) -> Result<Arc<Session>, Rejected> {
    let login = parse_login(login).map_err(|_| Rejected)?;
    match load_session(handles, &login.project, fingerprint).await {
        Ok(Some(session)) => Ok(Arc::new(session.with_gateway_target(login.target))),
        Ok(None) => Err(Rejected),
        Err(error) => {
            tracing::warn!(%error, "ssh login lookup failed");
            Err(Rejected)
        }
    }
}

async fn load_session(
    handles: &SshHandles,
    project_name: &str,
    fingerprint: &str,
) -> anyhow::Result<Option<Session>> {
    let Some(login) = find_ssh_key_project_login(handles, project_name, fingerprint).await? else {
        return Ok(None);
    };
    set_key_last_used_at(handles, fingerprint).await?;

    Ok(Some(
        Session::open(
            handles.clone(),
            login.owner,
            login.project,
            login.permissions,
            login.caches,
            true,
        )
        .await?,
    ))
}

pub async fn check_session_access_still_matches_login(
    session: &Session,
    fingerprint: &str,
) -> anyhow::Result<bool> {
    let login =
        find_ssh_key_project_login(&session.handles, &session.project.name, fingerprint).await?;
    Ok(login.is_some_and(|login| session.still_matches_access(&login)))
}

async fn set_key_last_used_at(handles: &SshHandles, fingerprint: &str) -> Result<(), DbErr> {
    ESshKey::update_many()
        .col_expr(CSshKey::LastUsedAt, Expr::value(now()))
        .filter(CSshKey::Fingerprint.eq(fingerprint))
        .exec(&handles.db.web_db)
        .await?;
    Ok(())
}

async fn find_ssh_key_project_login(
    handles: &SshHandles,
    project_name: &str,
    fingerprint: &str,
) -> anyhow::Result<Option<ProjectAccess>> {
    let Some(key) = ESshKey::find()
        .filter(CSshKey::Fingerprint.eq(fingerprint))
        .one(&handles.db.web_db)
        .await?
    else {
        return Ok(None);
    };
    match (key.owned_by, key.owned_by_project, key.permission) {
        (Some(user), None, None) => find_ssh_key_user_login(handles, user, project_name).await,
        (None, Some(project), Some(permission)) => {
            find_project_ssh_key_login(handles, key, project, permission, project_name).await
        }
        _ => Ok(None),
    }
}

async fn find_ssh_key_user_login(
    handles: &SshHandles,
    user: UserId,
    project_name: &str,
) -> anyhow::Result<Option<ProjectAccess>> {
    let Some(user) = by_id::<EUser, _>(&handles.db.web_db, user)
        .await?
        .filter(|u| u.active)
    else {
        return Ok(None);
    };

    let Some(project) =
        gradient_db::lookup::get_project_by_name(&handles.db, user.id, project_name.to_string())
            .await?
    else {
        return Ok(None);
    };

    let Some(permissions) =
        gradient_db::access::project_permission_mask(&handles.db.web_db, project.id, user.id)
            .await?
    else {
        return Ok(None);
    };

    let caches =
        gradient_db::cache_paths::project_read_caches(&handles.db.web_db, project.id).await?;
    Ok(Some(ProjectAccess {
        owner: SessionOwner::User(user),
        project,
        permissions,
        caches,
    }))
}

async fn find_project_ssh_key_login(
    handles: &SshHandles,
    key: MSshKey,
    project: ProjectId,
    permission: PermissionMask,
    project_name: &str,
) -> anyhow::Result<Option<ProjectAccess>> {
    let db = &handles.db.web_db;
    let Some(project) = by_id::<EProject, _>(db, project)
        .await?
        .filter(|project| project.name == project_name)
    else {
        return Ok(None);
    };
    if !can_start_project_work(db, &handles.db.config.trust, project.id).await? {
        return Ok(None);
    }

    let caches = gradient_db::cache_paths::project_read_caches(db, project.id).await?;
    Ok(Some(ProjectAccess {
        permissions: permission,
        owner: SessionOwner::ProjectSshKey(key),
        project,
        caches,
    }))
}

/// Reject job tokens for evaluations without project credentials first. Every session opened here can use those credentials.
pub async fn open_project_store_backend_for_api_key(
    handles: SshHandles,
    identity: SessionIdentity,
    project: ProjectId,
    key_project_mask: PermissionMask,
) -> anyhow::Result<Option<Arc<SshBackend>>> {
    let Some(access) = load_project_store_backend_record_for_api_key(
        &handles,
        identity,
        project,
        key_project_mask,
    )
    .await?
    else {
        return Ok(None);
    };
    let session = Session::open(
        handles,
        access.owner,
        access.project,
        access.permissions,
        access.caches,
        true,
    )
    .await?;
    Ok(Some(Arc::new(SshBackend::new(Arc::new(session)))))
}

pub async fn check_session_access_still_matches_api_key(
    backend: &SshBackend,
    identity: SessionIdentity,
    key_project_mask: PermissionMask,
) -> anyhow::Result<bool> {
    let session = backend.session();
    let access = load_project_store_backend_record_for_api_key(
        &session.handles,
        identity,
        session.project.id,
        key_project_mask,
    )
    .await?;
    Ok(access.is_some_and(|access| session.still_matches_access(&access)))
}

async fn load_project_store_backend_record_for_api_key(
    handles: &SshHandles,
    identity: SessionIdentity,
    project: ProjectId,
    key_project_mask: PermissionMask,
) -> anyhow::Result<Option<ProjectAccess>> {
    let db = &handles.db.web_db;
    let owner = match identity {
        SessionIdentity::User(user) => by_id::<EUser, _>(db, user)
            .await?
            .filter(|user| user.active)
            .map(SessionOwner::User),
        SessionIdentity::ProjectApiKey(key) => by_id::<EApi, _>(db, key)
            .await?
            .filter(|key| key.is_usable_at(now()))
            .map(SessionOwner::ProjectApiKey),
        SessionIdentity::ExecJob(job) => Some(SessionOwner::ExecJob(job)),
        SessionIdentity::ProjectSshKey(_) => None,
    };
    let Some(owner) = owner else {
        return Ok(None);
    };

    let Some(project) = by_id::<EProject, _>(db, project).await? else {
        return Ok(None);
    };

    let permissions = match &owner {
        SessionOwner::User(user) => {
            let Some(member_permissions) =
                gradient_db::access::project_permission_mask(db, project.id, user.id).await?
            else {
                return Ok(None);
            };
            member_permissions & key_project_mask
        }
        SessionOwner::ProjectApiKey(key) if key.owned_by_project == Some(project.id) => {
            if !can_start_project_work(db, &handles.db.config.trust, project.id).await? {
                return Ok(None);
            }
            key_project_mask
        }
        SessionOwner::ExecJob(_) => key_project_mask & mask_from(&[Permission::ViewProject]),
        SessionOwner::ProjectApiKey(_) | SessionOwner::ProjectSshKey(_) => return Ok(None),
    };
    if !mask_grants(permissions, Permission::ViewProject) {
        return Ok(None);
    }

    let caches = gradient_db::cache_paths::project_read_caches(db, project.id).await?;
    Ok(Some(ProjectAccess {
        owner,
        project,
        permissions,
        caches,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::state::TestState;
    use sea_orm::Value;
    use std::collections::BTreeMap;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHfwJ61+Nu5yJhfB3PfAyywWMtpJcwybHAVPzGWnPQ6v test";

    #[test]
    fn fingerprints_match_the_web_format() {
        let key = PublicKey::from_openssh(KEY).expect("key");
        assert_eq!(
            fingerprint(&key),
            "SHA256:oriknbp5Jg0jqvSVYJ2XG6wWsyBelapZTV+AMQTOowo"
        );
    }

    #[tokio::test]
    async fn an_unknown_key_is_rejected() {
        let db = mock_db()
            .append_query_results([Vec::<MSshKey>::new()])
            .into_connection();
        let state = TestState::new().web_db(db).build();

        let rejected = authorize(&SshHandles::for_tests(&state), "project", "SHA256:unknown").await;
        assert!(rejected.is_err());
    }

    #[tokio::test]
    async fn a_project_the_user_is_not_in_is_rejected_like_an_unknown_key() {
        let user = gradient_fixtures::rows::user();
        let key = MSshKey {
            owned_by: Some(user.id),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![key]])
            .append_query_results([vec![user]])
            .append_query_results([Vec::<MProject>::new()])
            .into_connection();
        let state = TestState::new().web_db(db).build();

        let rejected = authorize(
            &SshHandles::for_tests(&state),
            "someone-elses",
            "SHA256:known",
        )
        .await;
        assert_eq!(
            rejected.err().map(|r| r.to_string()),
            Some(Rejected.to_string())
        );
    }

    #[tokio::test]
    async fn open_session_loses_access_when_user_is_deactivated() {
        let user = gradient_fixtures::rows::user();
        let key = MSshKey {
            owned_by: Some(user.id),
            ..Default::default()
        };
        let deactivated = MUser {
            active: false,
            ..user.clone()
        };
        let db = mock_db()
            .append_query_results([vec![key]])
            .append_query_results([vec![deactivated]])
            .into_connection();
        let state = TestState::new().web_db(db).build();
        let session = Session::open(
            SshHandles::for_tests(&state),
            user,
            gradient_fixtures::rows::project(),
            0,
            Vec::new(),
            true,
        )
        .await
        .unwrap();

        let still = check_session_access_still_matches_login(&session, "SHA256:known")
            .await
            .unwrap();

        assert!(!still);
    }

    #[tokio::test]
    async fn api_key_store_access_check_returns_false_after_cache_removed_from_readable_caches() {
        let user = gradient_fixtures::rows::user();
        let project = gradient_fixtures::rows::project();
        let role = MRole {
            id: RoleId::now_v7(),
            permission: i64::MAX,
            ..Default::default()
        };
        let access = MProjectAccess {
            project: project.id,
            user: user.id,
            role: role.id,
            ..Default::default()
        };
        let cache = CacheId::now_v7();
        let readable_caches = |caches: &[CacheId]| -> Vec<BTreeMap<String, Value>> {
            caches
                .iter()
                .map(|cache| {
                    BTreeMap::from([("cache".to_owned(), Value::from(cache.into_inner()))])
                })
                .collect()
        };
        let mut db = mock_db();
        for caches in [&[cache][..], &[cache], &[]] {
            db = db
                .append_query_results([vec![user.clone()]])
                .append_query_results([vec![project.clone()]])
                .append_query_results([vec![access.clone()]])
                .append_query_results([vec![role.clone()]])
                .append_query_results([readable_caches(caches)]);
        }
        let state = TestState::new().web_db(db.into_connection()).build();
        let backend = open_project_store_backend_for_api_key(
            SshHandles::for_tests(&state),
            SessionIdentity::User(user.id),
            project.id,
            PermissionMask::MAX,
        )
        .await
        .unwrap()
        .expect("store backend opens");

        assert!(
            check_session_access_still_matches_api_key(
                &backend,
                SessionIdentity::User(user.id),
                PermissionMask::MAX
            )
            .await
            .unwrap()
        );
        assert!(
            !check_session_access_still_matches_api_key(
                &backend,
                SessionIdentity::User(user.id),
                PermissionMask::MAX
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn open_project_store_for_api_key_returns_no_store_without_project_view_permission() {
        let user = gradient_fixtures::rows::user();
        let project = gradient_fixtures::rows::project();
        let role = MRole {
            id: RoleId::now_v7(),
            permission: i64::MAX,
            ..Default::default()
        };
        let access = MProjectAccess {
            project: project.id,
            user: user.id,
            role: role.id,
            ..Default::default()
        };
        let cache = CacheId::now_v7();
        for key_mask in [mask_from(&[Permission::TriggerEvaluation]), 0] {
            let db = mock_db()
                .append_query_results([vec![user.clone()]])
                .append_query_results([vec![project.clone()]])
                .append_query_results([vec![access.clone()]])
                .append_query_results([vec![role.clone()]])
                .append_query_results([vec![BTreeMap::from([(
                    "cache".to_owned(),
                    Value::from(cache.into_inner()),
                )])]])
                .into_connection();
            let state = TestState::new().web_db(db).build();

            let backend = open_project_store_backend_for_api_key(
                SshHandles::for_tests(&state),
                SessionIdentity::User(user.id),
                project.id,
                key_mask,
            )
            .await
            .unwrap();

            assert!(backend.is_none(), "{key_mask:#x}");
        }
    }

    #[tokio::test]
    async fn a_deactivated_user_is_rejected() {
        let user = MUser {
            active: false,
            ..gradient_fixtures::rows::user()
        };
        let key = MSshKey {
            owned_by: Some(user.id),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![key]])
            .append_query_results([vec![user]])
            .into_connection();
        let state = TestState::new().web_db(db.clone()).build();

        assert!(
            authorize(&SshHandles::for_tests(&state), "project", "SHA256:known")
                .await
                .is_err()
        );
        let log = format!("{:?}", db.into_transaction_log());
        assert!(!log.contains("project_user"), "{log}");
    }

    #[tokio::test]
    async fn project_keys_are_refused_without_an_active_evaluator() {
        let test_db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let db = test_db.connection();
        let project = test_db.rows::<EProject>().await.remove(0);
        gradient_db::rows::insert::<ERole, _>(&db, gradient_fixtures::rows::admin_role())
            .await
            .expect("role");
        gradient_db::rows::insert::<EProjectUser, _>(
            &db,
            MProjectUser {
                project: project.id,
                ..gradient_fixtures::rows::project_member(
                    gradient_types::consts::BASE_ROLE_ADMIN_ID,
                )
            },
        )
        .await
        .expect("member");
        let permission = mask_from(&[Permission::ViewProject]);
        let ssh_key = gradient_db::rows::insert::<ESshKey, _>(
            &db,
            MSshKey {
                id: SshKeyId::now_v7(),
                owned_by_project: Some(project.id),
                public_key: KEY.into(),
                fingerprint: "SHA256:deploy".into(),
                permission: Some(permission),
                ..Default::default()
            },
        )
        .await
        .expect("project ssh key");
        let api_key = gradient_db::rows::insert::<EApi, _>(
            &db,
            MApi {
                id: ApiId::now_v7(),
                name: "release-bot".into(),
                key: "hash".into(),
                ..Default::default()
            }
            .set_owner_columns(ApiKeyOwner::Project(project.id)),
        )
        .await
        .expect("project key");
        let state = TestState::new()
            .web_db(db.clone())
            .worker_db(db)
            .config(|config| config.trust.require_active_evaluator = true)
            .build();
        let handles = SshHandles::for_tests(&state);
        let identity = SessionIdentity::ProjectApiKey(api_key.id);
        let backend = open_project_store_backend_for_api_key(
            handles.clone(),
            identity,
            project.id,
            permission,
        )
        .await
        .unwrap()
        .expect("an active admin");
        assert!(
            authorize(&handles, &project.name, &ssh_key.fingerprint)
                .await
                .is_ok()
        );

        test_db.execute("UPDATE \"user\" SET active = false").await;

        assert!(
            authorize(&handles, &project.name, &ssh_key.fingerprint)
                .await
                .is_err()
        );
        assert!(
            !check_session_access_still_matches_api_key(&backend, identity, permission)
                .await
                .unwrap()
        );
        test_db.finish().await;
    }

    #[tokio::test]
    async fn a_project_ssh_key_logs_in_only_to_its_own_project_with_its_stored_permissions() {
        let test_db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let db = test_db.connection();
        let project = test_db.rows::<EProject>().await.remove(0);
        let other = gradient_db::rows::insert::<EProject, _>(
            &db,
            MProject {
                id: ProjectId::now_v7(),
                name: "other-project".into(),
                ..project.clone()
            },
        )
        .await
        .expect("other project");
        let permission = mask_from(&[Permission::ViewProject, Permission::TriggerEvaluation]);
        let key = gradient_db::rows::insert::<ESshKey, _>(
            &db,
            MSshKey {
                id: SshKeyId::now_v7(),
                owned_by: None,
                owned_by_project: Some(project.id),
                name: "deploy".into(),
                public_key: KEY.into(),
                fingerprint: "SHA256:deploy".into(),
                permission: Some(permission),
                created_at: now(),
                last_used_at: None,
                created_by: None,
            },
        )
        .await
        .expect("project ssh key");
        let handles =
            SshHandles::for_tests(&TestState::new().web_db(db.clone()).worker_db(db).build());

        let session = authorize(&handles, &project.name, &key.fingerprint)
            .await
            .expect("own project");
        let refused = authorize(&handles, &other.name, &key.fingerprint).await;

        assert_eq!(
            session.owner.identity(),
            SessionIdentity::ProjectSshKey(key.id)
        );
        assert_eq!(session.project.id, project.id);
        assert_eq!(session.permissions, permission);
        assert!(refused.is_err());
        let stamped = test_db.find::<ESshKey>(key.id).await.expect("key row");
        assert!(stamped.last_used_at.is_some());
        test_db.finish().await;
    }

    #[tokio::test]
    async fn a_project_api_key_opens_only_its_own_project_store_with_its_stored_mask() {
        let test_db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let db = test_db.connection();
        let project = test_db.rows::<EProject>().await.remove(0);
        let other = gradient_db::rows::insert::<EProject, _>(
            &db,
            MProject {
                id: ProjectId::now_v7(),
                name: "other-project".into(),
                ..project.clone()
            },
        )
        .await
        .expect("other project");
        let cache = gradient_db::rows::insert::<ECache, _>(
            &db,
            gradient_fixtures::rows::cache_with_id(
                CacheId::now_v7(),
                "key-cache",
                gradient_fixtures::ids::user_id(),
            ),
        )
        .await
        .expect("cache");
        let insert_key = |owner: ApiKeyOwner| {
            let id = ApiId::now_v7();
            gradient_db::rows::insert::<EApi, _>(
                &db,
                MApi {
                    id,
                    name: "release-bot".into(),
                    key: id.to_string(),
                    created_at: now(),
                    last_used_at: now(),
                    ..Default::default()
                }
                .set_owner_columns(owner),
            )
        };
        let project_key = insert_key(ApiKeyOwner::Project(project.id))
            .await
            .expect("project key");
        let cache_key = insert_key(ApiKeyOwner::Cache(cache.id))
            .await
            .expect("cache key");
        let mask = mask_from(&[Permission::ViewProject, Permission::TriggerEvaluation]);
        let handles = SshHandles::for_tests(
            &TestState::new()
                .web_db(db.clone())
                .worker_db(db.clone())
                .build(),
        );
        let open = |key: ApiId, project: ProjectId| {
            open_project_store_backend_for_api_key(
                handles.clone(),
                SessionIdentity::ProjectApiKey(key),
                project,
                mask,
            )
        };

        let backend = open(project_key.id, project.id)
            .await
            .unwrap()
            .expect("own project");
        let identity = SessionIdentity::ProjectApiKey(project_key.id);

        assert_eq!(backend.session().owner.identity(), identity);
        assert_eq!(backend.session().permissions, mask);
        let job_backend = open_project_store_backend_for_api_key(
            handles.clone(),
            SessionIdentity::ExecJob(ExecJobId::now_v7()),
            project.id,
            mask,
        )
        .await
        .unwrap()
        .expect("a job token reads the store of its project");
        assert_eq!(
            job_backend.session().permissions,
            mask_from(&[Permission::ViewProject])
        );
        assert!(open(project_key.id, other.id).await.unwrap().is_none());
        assert!(open(cache_key.id, project.id).await.unwrap().is_none());
        assert!(
            check_session_access_still_matches_api_key(&backend, identity, mask)
                .await
                .unwrap()
        );
        EApi::update_many()
            .col_expr(CApi::RevokedAt, Expr::value(now()))
            .filter(CApi::Id.eq(project_key.id))
            .exec(&db)
            .await
            .expect("revoke");
        assert!(
            !check_session_access_still_matches_api_key(&backend, identity, mask)
                .await
                .unwrap()
        );
        test_db.finish().await;
    }
}
