/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gradient_storage::PartialWriter;
use gradient_storage::admission::{ObjectKey, UploadPermit, UploadReservation};
use gradient_types::ids::{CacheId, DispatchedJobId, ProjectId};
use gradient_wire::types::{UploadMetadata, UploadObject};

use super::super::inbound::UploadAssignment;
use super::output_bytes::OutputByteReservation;

pub(in crate::handler) enum Transfer {
    Passthrough(Box<PartialWriter>),
    Put,
    PutToTemporaryUploadObject {
        temporary_nar_storage_key: String,
    },
    Multipart {
        upload_id: String,
        temporary_nar_storage_key: String,
    },
}

pub(in crate::handler) struct TemporaryNarUploadObject {
    pub temporary_nar_storage_key: String,
    pub multipart_upload_id: Option<String>,
}

impl Transfer {
    pub(in crate::handler) fn to_temporary_nar_upload_object(
        &self,
    ) -> Option<TemporaryNarUploadObject> {
        match self {
            Transfer::Multipart {
                upload_id,
                temporary_nar_storage_key,
            } => Some(TemporaryNarUploadObject {
                temporary_nar_storage_key: temporary_nar_storage_key.clone(),
                multipart_upload_id: Some(upload_id.clone()),
            }),
            Transfer::PutToTemporaryUploadObject {
                temporary_nar_storage_key,
            } => Some(TemporaryNarUploadObject {
                temporary_nar_storage_key: temporary_nar_storage_key.clone(),
                multipart_upload_id: None,
            }),
            Transfer::Passthrough(_) | Transfer::Put => None,
        }
    }
}

pub(in crate::handler) enum Lease {
    Idle { last: Instant, idle: Duration },
    Until(Instant),
}

impl Lease {
    fn expired(&self, now: Instant) -> bool {
        match self {
            Lease::Idle { last, idle } => now.duration_since(*last) > *idle,
            Lease::Until(deadline) => now > *deadline,
        }
    }

    pub(in crate::handler) fn touch(&mut self, now: Instant) {
        if let Lease::Idle { last, .. } = self {
            *last = now;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::handler) enum UploadedStorePathDeriverChoice {
    DispatchedBuildJobOutputDerivation { dispatched_deriver_path: String },
    NoRecordedDeriver,
    UseWorkerStatedDeriver,
}

pub(in crate::handler) struct Queued {
    pub assignment: UploadAssignment,
    pub project: ProjectId,
    pub object: UploadObject,
    pub segment_cache: Option<CacheId>,
    pub size: u64,
    pub output_byte_reservation: Option<OutputByteReservation>,
    pub early_upload: Option<UploadReservation>,
}

pub(in crate::handler) struct Granted {
    pub key: ObjectKey,
    pub segment_cache: Option<CacheId>,
    pub assignment: UploadAssignment,
    pub project: ProjectId,
    pub object: UploadObject,
    pub size: u64,
    pub permit: UploadPermit,
    pub output_byte_reservation: Option<OutputByteReservation>,
    pub early_upload: Option<UploadReservation>,
    pub transfer: Transfer,
    pub lease: Lease,
    /// An `UploadFinished` can overtake the final passed-through chunk.
    pub finished: Option<UploadMetadata>,
    pub final_seen: bool,
}

enum Entry {
    Queued(Box<Queued>),
    Granted(Box<Granted>),
}

impl Entry {
    fn assignment(&self) -> &UploadAssignment {
        match self {
            Entry::Queued(q) => &q.assignment,
            Entry::Granted(g) => &g.assignment,
        }
    }
}

#[derive(Default)]
pub(in crate::handler) struct UploadTable {
    entries: HashMap<u64, Entry>,
}

impl UploadTable {
    pub(in crate::handler) fn queue(&mut self, id: u64, queued: Queued) -> bool {
        if self.entries.contains_key(&id) {
            return false;
        }
        self.entries.insert(id, Entry::Queued(Box::new(queued)));
        true
    }

    pub(in crate::handler) fn queued(&self, id: u64) -> Option<&Queued> {
        match self.entries.get(&id)? {
            Entry::Queued(q) => Some(q),
            Entry::Granted(_) => None,
        }
    }

    pub(in crate::handler) fn take_queued(&mut self, id: u64) -> Option<Queued> {
        match self.entries.remove(&id)? {
            Entry::Queued(q) => Some(*q),
            granted => {
                self.entries.insert(id, granted);
                None
            }
        }
    }

    pub(in crate::handler) fn grant(&mut self, id: u64, granted: Granted) {
        self.entries.insert(id, Entry::Granted(Box::new(granted)));
    }

    pub(in crate::handler) fn granted_mut(&mut self, id: u64) -> Option<&mut Granted> {
        match self.entries.get_mut(&id)? {
            Entry::Granted(g) => Some(g),
            Entry::Queued(_) => None,
        }
    }

    pub(in crate::handler) fn take_granted(&mut self, id: u64) -> Option<Granted> {
        match self.entries.remove(&id)? {
            Entry::Granted(g) => Some(*g),
            queued => {
                self.entries.insert(id, queued);
                None
            }
        }
    }

    pub(in crate::handler) fn remove(&mut self, id: u64) -> Option<Granted> {
        match self.entries.remove(&id)? {
            Entry::Granted(g) => Some(*g),
            Entry::Queued(_) => None,
        }
    }

    pub(in crate::handler) fn forget_job(
        &mut self,
        job_id: &str,
        assignment_id: Option<DispatchedJobId>,
    ) -> Vec<(u64, Option<Granted>)> {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                let assignment = e.assignment();
                assignment.job_id == job_id
                    && (assignment_id.is_none() || assignment.id == assignment_id)
            })
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let granted = match self.entries.remove(&id)? {
                    Entry::Granted(g) => Some(*g),
                    Entry::Queued(_) => None,
                };
                Some((id, granted))
            })
            .collect()
    }

    pub(in crate::handler) fn drain_granted(&mut self) -> Vec<Granted> {
        self.entries
            .drain()
            .filter_map(|(_, e)| match e {
                Entry::Granted(g) => Some(*g),
                Entry::Queued(_) => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(in crate::handler) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::handler) fn expired(&mut self, now: Instant) -> Vec<(u64, Granted)> {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| matches!(e, Entry::Granted(g) if g.lease.expired(now)))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take_granted(id).map(|g| (id, g)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_storage::PartialStore;
    use gradient_storage::admission::{Admitted, Limits, UploadAdmission};
    use std::sync::Arc;
    use std::time::Duration;

    fn nar(i: u8) -> UploadObject {
        UploadObject::Nar {
            store_path: format!(
                "/nix/store/{}-p",
                char::from(b'a' + i).to_string().repeat(32)
            ),
        }
    }

    fn build_queued_worker_upload_entry(job_id: &str, object: UploadObject, size: u64) -> Queued {
        Queued {
            assignment: UploadAssignment {
                job_id: job_id.into(),
                ..Default::default()
            },
            project: ProjectId::nil(),
            object,
            segment_cache: None,
            size,
            output_byte_reservation: None,
            early_upload: None,
        }
    }

    async fn permit(
        admission: &Arc<UploadAdmission>,
        id: u64,
    ) -> (gradient_storage::admission::AdmissionSession, UploadPermit) {
        let (session, mut rx) = admission.open_session("test");
        session.request(id, ObjectKey::Nar(id.to_string()), 1, false);
        let Some(Admitted { permit, .. }) = rx.recv().await else {
            panic!("granted")
        };
        (session, permit)
    }

    #[tokio::test]
    async fn an_idle_passthrough_lease_expires_into_retry() {
        let admission = UploadAdmission::new(Limits {
            concurrency: 4,
            bytes: u64::MAX,
        });
        let dir = tempfile::TempDir::new().unwrap();
        let partials = PartialStore::new(dir.path()).unwrap();
        let writer = partials.open_writer("peer/a", "a", 0, 0).await.unwrap();
        let (_session, permit) = permit(&admission, 1).await;
        let mut table = UploadTable::default();
        let start = Instant::now();
        assert!(table.queue(1, build_queued_worker_upload_entry("build:1", nar(0), 10)));
        table.grant(
            1,
            Granted {
                key: ObjectKey::Nar("a".repeat(32)),
                segment_cache: None,
                assignment: UploadAssignment {
                    job_id: "build:1".into(),
                    ..Default::default()
                },
                project: ProjectId::nil(),
                object: nar(0),
                size: 10,
                permit,
                output_byte_reservation: None,
                early_upload: None,
                transfer: Transfer::Passthrough(Box::new(writer)),
                lease: Lease::Idle {
                    last: start,
                    idle: Duration::from_secs(300),
                },
                finished: None,
                final_seen: false,
            },
        );

        assert!(table.expired(start + Duration::from_secs(299)).is_empty());
        let expired = table.expired(start + Duration::from_secs(301));
        assert_eq!(
            expired.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![1]
        );
        drop(expired);
        assert_eq!(
            admission.in_flight(),
            0,
            "an expired lease returns its permit"
        );
    }

    #[tokio::test]
    async fn a_touched_passthrough_lease_stays_alive() {
        let admission = UploadAdmission::new(Limits {
            concurrency: 4,
            bytes: u64::MAX,
        });
        let (_session, permit) = permit(&admission, 1).await;
        let mut table = UploadTable::default();
        let start = Instant::now();
        table.queue(1, build_queued_worker_upload_entry("build:1", nar(0), 10));
        table.grant(
            1,
            Granted {
                key: ObjectKey::Nar("a".repeat(32)),
                segment_cache: None,
                assignment: UploadAssignment {
                    job_id: "build:1".into(),
                    ..Default::default()
                },
                project: ProjectId::nil(),
                object: nar(0),
                size: 10,
                permit,
                output_byte_reservation: None,
                early_upload: None,
                transfer: Transfer::Put,
                lease: Lease::Idle {
                    last: start,
                    idle: Duration::from_secs(300),
                },
                finished: None,
                final_seen: false,
            },
        );
        table
            .granted_mut(1)
            .unwrap()
            .lease
            .touch(start + Duration::from_secs(200));
        assert!(table.expired(start + Duration::from_secs(400)).is_empty());
    }

    #[test]
    fn a_duplicate_request_id_is_refused() {
        let mut table = UploadTable::default();
        assert!(table.queue(1, build_queued_worker_upload_entry("build:1", nar(0), 1)));
        assert!(!table.queue(1, build_queued_worker_upload_entry("build:1", nar(1), 1)));
    }

    #[test]
    fn forgetting_a_job_returns_only_its_requests() {
        let mut table = UploadTable::default();
        table.queue(1, build_queued_worker_upload_entry("build:1", nar(0), 1));
        table.queue(2, build_queued_worker_upload_entry("build:2", nar(1), 1));
        table.queue(3, build_queued_worker_upload_entry("build:1", nar(2), 1));
        let mut ids: Vec<u64> = table
            .forget_job("build:1", None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 3]);
        assert!(table.take_queued(2).is_some());
    }

    #[test]
    fn a_withdrawn_assignment_keeps_the_requests_of_the_next_one() {
        let assignments = [DispatchedJobId::now_v7(), DispatchedJobId::now_v7()];
        let mut table = UploadTable::default();
        for (request_id, assignment) in (1..).zip(assignments) {
            let mut queued = build_queued_worker_upload_entry("build:1", nar(0), 1);
            queued.assignment.id = Some(assignment);
            table.queue(request_id, queued);
        }

        assert_eq!(table.forget_job("build:1", Some(assignments[0])).len(), 1);

        assert!(table.take_queued(1).is_none());
        assert!(table.take_queued(2).is_some());
    }
}
