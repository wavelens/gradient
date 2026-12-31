/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_git_host::reporter::CiReporter;

pub(crate) struct PullRequestComment<'a> {
    pub reporter: &'a dyn CiReporter,
    pub owner: &'a str,
    pub repo: &'a str,
    pub pr_number: u64,
}

impl PullRequestComment<'_> {
    pub(crate) async fn post_or_edit(
        &self,
        comment_id: Option<i64>,
        body: &str,
    ) -> Result<Option<i64>> {
        if let Some(id) = comment_id
            && self
                .reporter
                .edit_pr_comment(self.owner, self.repo, self.pr_number, id, body)
                .await?
        {
            return Ok(None);
        }

        self.reporter
            .post_pr_comment(self.owner, self.repo, self.pr_number, body)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use gradient_git_host::reporter::CiReport;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct FakeHost {
        comments: Mutex<Vec<(i64, String)>>,
    }

    #[async_trait]
    impl CiReporter for FakeHost {
        async fn report(&self, _report: &CiReport) -> Result<Option<crate::CommitStatusId>> {
            Ok(None)
        }

        async fn post_pr_comment(
            &self,
            _: &str,
            _: &str,
            _: u64,
            body: &str,
        ) -> Result<Option<i64>> {
            let mut comments = self.comments.lock().unwrap();
            let id = 100 + comments.len() as i64;
            comments.push((id, body.to_owned()));
            Ok(Some(id))
        }

        async fn edit_pr_comment(
            &self,
            _: &str,
            _: &str,
            _: u64,
            id: i64,
            body: &str,
        ) -> Result<bool> {
            let mut comments = self.comments.lock().unwrap();
            let Some(comment) = comments.iter_mut().find(|(c, _)| *c == id) else {
                return Ok(false);
            };
            comment.1 = body.to_owned();
            Ok(true)
        }
    }

    fn comment(host: &FakeHost) -> PullRequestComment<'_> {
        PullRequestComment {
            reporter: host,
            owner: "acme",
            repo: "widgets",
            pr_number: 7,
        }
    }

    #[tokio::test]
    async fn a_second_body_edits_the_same_comment() {
        let host = FakeHost::default();
        let first = comment(&host).post_or_edit(None, "first").await.unwrap();
        assert_eq!(first, Some(100));

        let second = comment(&host).post_or_edit(first, "second").await.unwrap();
        assert_eq!(second, None);
        assert_eq!(
            *host.comments.lock().unwrap(),
            vec![(100, "second".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_deleted_comment_is_posted_again() {
        let host = FakeHost::default();
        let posted = comment(&host).post_or_edit(Some(42), "body").await.unwrap();
        assert_eq!(posted, Some(100));
        assert_eq!(
            *host.comments.lock().unwrap(),
            vec![(100, "body".to_owned())]
        );
    }
}
