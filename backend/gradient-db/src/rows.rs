/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::is_foreign_key_violation;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, DbErr, EntityTrait, IdenStatic, IntoActiveModel, Iterable,
    PrimaryKeyToColumn, PrimaryKeyTrait, QueryFilter, TransactionTrait,
};

pub async fn insert<E, C>(db: &C, row: E::Model) -> Result<E::Model, DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    row.into_active_model().insert(db).await
}

pub async fn upsert_row<E, C>(db: &C, row: E::Model) -> Result<E::Model, DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    let key: Vec<E::Column> = E::PrimaryKey::iter()
        .map(PrimaryKeyToColumn::into_column)
        .collect();
    let is_key = |column: &E::Column| key.iter().any(|k| k.as_str() == column.as_str());
    let overwrite = OnConflict::columns(key.iter().copied())
        .update_columns(E::Column::iter().filter(|column| !is_key(column)))
        .to_owned();
    E::insert(row.into_active_model())
        .on_conflict(overwrite)
        .exec_with_returning(db)
        .await
}

pub async fn update<E, C>(db: &C, row: E::ActiveModel) -> Result<E::Model, DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    row.update(db).await
}

pub async fn update_where<E, C>(
    db: &C,
    row: E::ActiveModel,
    unchanged: Condition,
) -> Result<Option<E::Model>, DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    match E::update(row).validate()?.filter(unchanged).exec(db).await {
        Ok(model) => Ok(Some(model)),
        Err(DbErr::RecordNotUpdated) => Ok(None),
        Err(err) => Err(err),
    }
}

pub async fn delete<E, C>(db: &C, row: E::Model) -> Result<(), DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    row.into_active_model().delete(db).await?;
    Ok(())
}

/// Projects, caches, tasks and users can have millions of rows. Deleting those rows can take
/// longer than the statement timeout of a web request.
pub async fn delete_with_cascade<E>(db: &DatabaseConnection, row: E::Model) -> Result<(), DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
{
    let transaction = db.begin().await?;
    transaction
        .execute_unprepared("SET LOCAL statement_timeout = 0")
        .await?;
    delete::<E, _>(&transaction, row).await?;
    transaction.commit().await
}

pub async fn delete_was_present<E, C>(db: &C, row: E::Model) -> Result<bool, DbErr>
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
    C: ConnectionTrait,
{
    let deleted = row.into_active_model().delete(db).await?;
    Ok(deleted.rows_affected > 0)
}

pub async fn delete_row_if_unreferenced<E>(
    db: &DatabaseTransaction,
    id: <E::PrimaryKey as PrimaryKeyTrait>::ValueType,
) -> Result<bool, DbErr>
where
    E: EntityTrait,
{
    let savepoint = db.begin().await?;
    match E::delete_by_id(id).exec(&savepoint).await {
        Ok(_) => {
            savepoint.commit().await?;
            Ok(true)
        }
        Err(err) if is_foreign_key_violation(&err) => {
            savepoint.rollback().await?;
            Ok(false)
        }
        Err(err) => Err(err),
    }
}
