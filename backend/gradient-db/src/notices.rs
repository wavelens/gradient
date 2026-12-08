/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeOwner {
    Server,
    Project(ProjectId),
    Cache(CacheId),
}

impl NoticeOwner {
    fn owned(self) -> Condition {
        match self {
            Self::Server => Condition::all()
                .add(CNotice::Project.is_null())
                .add(CNotice::Cache.is_null()),
            Self::Project(project) => Condition::all().add(CNotice::Project.eq(project)),
            Self::Cache(cache) => Condition::all().add(CNotice::Cache.eq(cache)),
        }
    }

    fn shown(self) -> Condition {
        match self {
            Self::Server => self.owned(),
            Self::Project(_) | Self::Cache(_) => Condition::any()
                .add(self.owned())
                .add(Self::Server.owned()),
        }
    }
}

pub async fn visible_notices<C: ConnectionTrait>(
    db: &C,
    filter: NoticeOwner,
    now: NaiveDateTime,
) -> Result<Vec<MNotice>, DbErr> {
    ENotice::find()
        .filter(filter.shown())
        .filter(CNotice::ShowFrom.lte(now))
        .filter(
            Condition::any()
                .add(CNotice::ShowUntil.is_null())
                .add(CNotice::ShowUntil.gt(now)),
        )
        .order_by_desc(CNotice::Level)
        .order_by_desc(CNotice::ShowFrom)
        .order_by_desc(CNotice::Id)
        .all(db)
        .await
}

pub async fn list<C: ConnectionTrait>(db: &C, filter: NoticeOwner) -> Result<Vec<MNotice>, DbErr> {
    ENotice::find()
        .filter(filter.owned())
        .order_by_desc(CNotice::CreatedAt)
        .order_by_desc(CNotice::Id)
        .all(db)
        .await
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    filter: NoticeOwner,
    id: NoticeId,
) -> Result<Option<MNotice>, DbErr> {
    ENotice::find_by_id(id).filter(filter.owned()).one(db).await
}

pub async fn insert<C: ConnectionTrait>(db: &C, notice: MNotice) -> Result<MNotice, DbErr> {
    notice.into_active_model().insert(db).await
}

pub async fn update<C: ConnectionTrait>(db: &C, notice: ANotice) -> Result<MNotice, DbErr> {
    notice.update(db).await
}

pub async fn delete<C: ConnectionTrait>(
    db: &C,
    filter: NoticeOwner,
    id: NoticeId,
) -> Result<bool, DbErr> {
    let result = ENotice::delete_many()
        .filter(filter.owned())
        .filter(CNotice::Id.eq(id))
        .exec(db)
        .await?;
    Ok(result.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use gradient_entity::notice::NoticeSeverity;
    use gradient_fixtures::shape::shape;

    fn notice(
        project: Option<ProjectId>,
        level: NoticeSeverity,
        title: &str,
        show_from: NaiveDateTime,
        show_until: Option<NaiveDateTime>,
    ) -> MNotice {
        MNotice {
            id: NoticeId::now_v7(),
            project,
            cache: None,
            level,
            title: title.into(),
            message: String::new(),
            show_from,
            show_until,
            created_by: None,
            created_at: show_from,
            updated_at: show_from,
        }
    }

    #[tokio::test]
    async fn project_notices_show_the_visible_project_and_server_notices_by_level() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let project = db.project_of(evaluation).await;
        let conn = db.connection();
        let now = gradient_types::now();
        let hour = TimeDelta::hours(1);
        let rows = [
            notice(
                Some(project),
                NoticeSeverity::Info,
                "older info",
                now - hour * 2,
                None,
            ),
            notice(
                Some(project),
                NoticeSeverity::Info,
                "newer info",
                now - hour,
                None,
            ),
            notice(
                Some(project),
                NoticeSeverity::Warning,
                "warning",
                now - hour * 3,
                Some(now + hour),
            ),
            notice(
                Some(project),
                NoticeSeverity::Urgent,
                "expired",
                now - hour * 2,
                Some(now - hour),
            ),
            notice(
                Some(project),
                NoticeSeverity::Urgent,
                "upcoming",
                now + hour,
                None,
            ),
            notice(
                None,
                NoticeSeverity::Urgent,
                "server urgent",
                now - hour,
                None,
            ),
            notice(
                None,
                NoticeSeverity::Warning,
                "server warning",
                now - hour,
                None,
            ),
        ];
        for row in rows {
            insert(&conn, row).await.expect("insert");
        }

        let titles = |rows: Vec<MNotice>| rows.into_iter().map(|row| row.title).collect::<Vec<_>>();
        let shown = visible_notices(&conn, NoticeOwner::Project(project), now)
            .await
            .expect("visible project notices");
        assert_eq!(
            titles(shown),
            [
                "server urgent",
                "server warning",
                "warning",
                "newer info",
                "older info"
            ]
        );
        let server = visible_notices(&conn, NoticeOwner::Server, now)
            .await
            .expect("visible server notices");
        assert_eq!(titles(server), ["server urgent", "server warning"]);
        db.finish().await;
    }
}
