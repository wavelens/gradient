/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
};

pub async fn list<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MProjectNixChannel>, DbErr> {
    EProjectNixChannel::find()
        .filter(CProjectNixChannel::Project.eq(project))
        .order_by_asc(CProjectNixChannel::Name)
        .all(db)
        .await
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<Option<MProjectNixChannel>, DbErr> {
    EProjectNixChannel::find()
        .filter(CProjectNixChannel::Project.eq(project))
        .filter(CProjectNixChannel::Name.eq(name))
        .one(db)
        .await
}

pub async fn insert<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
    url: &str,
    created_by: Option<UserId>,
) -> Result<MProjectNixChannel, DbErr> {
    crate::rows::insert::<EProjectNixChannel, _>(
        db,
        MProjectNixChannel {
            id: ProjectNixChannelId::now_v7(),
            project,
            name: name.to_owned(),
            url: url.to_owned(),
            managed: false,
            created_by,
            created_at: gradient_types::now(),
        },
    )
    .await
}

pub async fn update_url<C: ConnectionTrait>(
    db: &C,
    channel: MProjectNixChannel,
    url: &str,
) -> Result<MProjectNixChannel, DbErr> {
    let mut row: AProjectNixChannel = channel.into();
    row.url = Set(url.to_owned());
    crate::rows::update::<EProjectNixChannel, _>(db, row).await
}

pub async fn upsert<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
    url: &str,
    managed: bool,
) -> Result<MProjectNixChannel, DbErr> {
    let row = AProjectNixChannel {
        id: Set(ProjectNixChannelId::now_v7()),
        project: Set(project),
        name: Set(name.to_owned()),
        url: Set(url.to_owned()),
        managed: Set(managed),
        created_by: Set(None),
        created_at: Set(gradient_types::now()),
    };
    EProjectNixChannel::insert(row)
        .on_conflict(
            OnConflict::columns([CProjectNixChannel::Project, CProjectNixChannel::Name])
                .update_columns([CProjectNixChannel::Url, CProjectNixChannel::Managed])
                .to_owned(),
        )
        .exec_with_returning(db)
        .await
}

pub async fn delete<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<bool, DbErr> {
    let result = EProjectNixChannel::delete_many()
        .filter(CProjectNixChannel::Project.eq(project))
        .filter(CProjectNixChannel::Name.eq(name))
        .exec(db)
        .await?;
    Ok(result.rows_affected > 0)
}

pub async fn delete_managed_except<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    keep: &[String],
) -> Result<u64, DbErr> {
    let result = EProjectNixChannel::delete_many()
        .filter(CProjectNixChannel::Project.eq(project))
        .filter(CProjectNixChannel::Managed.eq(true))
        .filter(CProjectNixChannel::Name.is_not_in(keep.iter().cloned()))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn upsert_marks_managed_and_delete_managed_except_keeps_declared_and_unmanaged_channels()
    {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .unwrap();
        let project = crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .unwrap()
            .id;

        let added = insert(&conn, project, "mine", "https://a.example/c", None)
            .await
            .unwrap();
        let changed = update_url(&conn, added, "https://b.example/c")
            .await
            .unwrap();
        upsert(&conn, project, "nixpkgs", "https://old.example/n", true)
            .await
            .unwrap();
        let replaced = upsert(&conn, project, "nixpkgs", "https://new.example/n", true)
            .await
            .unwrap();
        upsert(&conn, project, "dropped", "https://x.example/d", true)
            .await
            .unwrap();
        let duplicate = insert(&conn, project, "mine", "https://c.example/c", None).await;

        let removed = delete_managed_except(&conn, project, &["nixpkgs".to_owned()])
            .await
            .unwrap();
        let names: Vec<String> = list(&conn, project)
            .await
            .unwrap()
            .into_iter()
            .map(|channel| channel.name)
            .collect();

        assert_eq!(changed.url, "https://b.example/c");
        assert_eq!(
            (replaced.url.as_str(), replaced.managed),
            ("https://new.example/n", true)
        );
        assert!(duplicate.is_err());
        assert_eq!(removed, 1);
        assert_eq!(names, ["mine", "nixpkgs"]);
        assert!(delete(&conn, project, "mine").await.unwrap());
        assert!(one(&conn, project, "mine").await.unwrap().is_none());
        db.finish().await;
    }
}
