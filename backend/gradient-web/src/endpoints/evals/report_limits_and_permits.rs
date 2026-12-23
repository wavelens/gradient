/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Mutex, MutexGuard, PoisonError};

use gradient_types::ids::UserId;

use super::refusal::EvaluationRefusal;

const REPORTS_PER_SERVER: usize = 2;

#[derive(Debug, Default)]
pub struct ReportLimit {
    users: Mutex<Vec<UserId>>,
}

pub(super) struct ReportPermit<'a> {
    limit: &'a ReportLimit,
    user: UserId,
}

impl ReportLimit {
    pub(super) fn try_take_permit(
        &self,
        user: UserId,
    ) -> Result<ReportPermit<'_>, EvaluationRefusal> {
        let mut users = self.users();
        if users.len() >= REPORTS_PER_SERVER || users.contains(&user) {
            return Err(EvaluationRefusal::ReportLimitReached);
        }
        users.push(user);
        Ok(ReportPermit { limit: self, user })
    }

    fn users(&self) -> MutexGuard<'_, Vec<UserId>> {
        self.users.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for ReportPermit<'_> {
    fn drop(&mut self) {
        self.limit.users().retain(|user| *user != self.user);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_report_per_user_two_per_server_and_finished_report_frees_place() {
        let limit = ReportLimit::default();
        let [first, second, third] = [(); 3].map(|()| UserId::now_v7());

        let permit = limit.try_take_permit(first).expect("first report");
        assert!(limit.try_take_permit(first).is_err());
        let _second = limit.try_take_permit(second).expect("second user");
        assert!(limit.try_take_permit(third).is_err());

        drop(permit);
        assert!(limit.try_take_permit(second).is_err());
        assert!(limit.try_take_permit(third).is_ok());
    }
}
