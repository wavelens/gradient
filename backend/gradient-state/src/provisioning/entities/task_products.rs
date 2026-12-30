/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::reconciliation::{log_deleted_products, log_kept_editable_entry};
use super::super::{DynError, StateApplicator, WarningWriters, lookup_id};
use super::project_sbom_settings::{
    warn_deleting_project_skips_state, warn_state_overrides_user_entry,
};
use crate::config::StateTask;
use gradient_ci::product_releases::{
    RefusedChangeError, delete_product_unless_published_sbom, save_task_product,
};
use gradient_db::product_releases::of_products;
use gradient_db::products::{
    LockError, count_published_sboms, lock_products_by_condition, lock_project_tasks_for_update,
};
use gradient_db::rows::upsert_row;
use gradient_types::*;
use sea_orm::ColumnTrait;
use sea_orm::sea_query::ExprTrait;
use std::collections::HashMap;

impl StateApplicator<'_> {
    pub(crate) async fn apply_task_products(
        &self,
        tasks: &HashMap<String, StateTask>,
        delete_missing_rows: bool,
        delete_state: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let project_map = self.project_lookup().await?;
        for task in tasks.values() {
            let project = lookup_id(&project_map, &task.project, "Project")?;
            let by_name = CTask::Name.eq(&task.name).and(CTask::Project.eq(project));
            let locked = lock_project_tasks_for_update(self.db, project, by_name).await;
            if let Err(LockError::DeleteInProgress) = locked {
                warn_deleting_project_skips_state(&format!("tasks.{}.products", task.name));
                continue;
            }
            for id in locked? {
                let in_task = CProduct::Task.eq(id);
                let mut unmatched_rows =
                    lock_products_by_condition(self.db, project, in_task).await?;
                for product in &task.products {
                    let option = format!("tasks.{}.products.{}", task.name, product.name);
                    let name = product.name.trim();
                    let before = unmatched_rows.extract_if(.., |row| row.name == name).next();
                    if let Some(saved) = before.as_ref().filter(|saved| !saved.managed) {
                        warn_state_overrides_user_entry(
                            warning_writers,
                            &option,
                            &[
                                (
                                    "tag_patterns",
                                    !saved.tag_patterns.is_empty()
                                        && product.tag_patterns.is_empty(),
                                ),
                                (
                                    "next_release_branch",
                                    saved.next_release_branch.is_some()
                                        && product.next_release_branch.is_none(),
                                ),
                                (
                                    "publish_only_when_complete",
                                    saved.publish_only_when_complete
                                        && !product.publish_only_when_complete,
                                ),
                                (
                                    "attach_to_git_host_release",
                                    saved.attach_to_git_host_release
                                        && !product.attach_to_git_host_release,
                                ),
                                ("public_page", saved.public_page && !product.public_page),
                            ],
                        );
                    }
                    let request = product.to_product_request();
                    save_task_product(self.db, id, before.as_ref(), request).await?;
                }
                unmatched_rows.retain(|row| row.managed && delete_missing_rows);
                for mut product in unmatched_rows {
                    let name = format!("{}/{}", task.name, product.name);
                    if delete_state {
                        let releases = of_products(self.db, &[product.id]).await?;
                        match delete_product_unless_published_sbom(self.db, product.id).await {
                            Err(RefusedChangeError::PublishedSbomExists) => {}
                            deleted => {
                                deleted?;
                                warning_writers.push(Box::new(move || {
                                    log_deleted_products("product", &name, &releases);
                                }));
                                continue;
                            }
                        }
                    }
                    let published_sboms =
                        count_published_sboms(self.db, CProduct::Id.eq(product.id)).await?;
                    product.managed = false;
                    upsert_row::<EProduct, _>(self.db, product).await?;
                    log_kept_editable_entry("product", &name, published_sboms);
                }
            }
        }
        Ok(())
    }
}
