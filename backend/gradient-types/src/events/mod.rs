/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The pending deliveries are storing each [`Event`] by its Rust variant name. The published
//! [`Envelope`] is carrying its dotted name.

pub mod access_recheck;
pub mod audit;
pub mod build;
mod bus;
pub mod cache;
mod envelope;
pub mod evaluation;
pub mod exec_job;
mod filter;
pub mod fork_pull_request_approval_events;
pub mod gc;
pub mod graph;
pub mod names;
pub mod proto;
pub mod vm;
pub mod webhook;
pub mod worker;
pub mod worker_demand;

pub use bus::{EVENT_BUS_CAPACITY, EventBus, EventRx};
pub use envelope::Envelope;
pub use filter::EventFilter;

use crate::ids::{CacheId, ProjectId, TaskId, TeamId};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventOwner {
    pub project: Option<ProjectId>,
    pub task: Option<TaskId>,
    pub cache: Option<CacheId>,
    pub team: Option<TeamId>,
}

impl EventOwner {
    pub fn project(project: ProjectId) -> Self {
        Self {
            project: Some(project),
            ..Self::default()
        }
    }

    pub fn task(project: ProjectId, task: TaskId) -> Self {
        Self {
            project: Some(project),
            task: Some(task),
            ..Self::default()
        }
    }

    pub fn project_cache(project: ProjectId, cache: CacheId) -> Self {
        Self {
            project: Some(project),
            cache: Some(cache),
            ..Self::default()
        }
    }

    pub fn cache(cache: CacheId) -> Self {
        Self {
            cache: Some(cache),
            ..Self::default()
        }
    }

    pub fn team(team: TeamId) -> Self {
        Self {
            team: Some(team),
            ..Self::default()
        }
    }
}

pub trait EventKind: Serialize {
    const NAME: &'static str;
    const DURABLE: bool;
    const SENT_TO_OTHER_INSTANCES: bool = true;
    const NAMES: &'static [&'static str] = &[Self::NAME];

    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::NAME)
    }

    fn owner(&self) -> EventOwner {
        EventOwner::default()
    }

    fn key(&self) -> Option<String> {
        None
    }

    fn personal(&self) -> bool {
        false
    }

    fn status_name(&self) -> Option<String> {
        None
    }
}

pub(crate) fn status_as_snake_case_name(status: impl std::fmt::Debug) -> String {
    let variant = format!("{status:?}");
    let mut name = String::with_capacity(variant.len() + 4);
    for (index, character) in variant.chars().enumerate() {
        if character.is_uppercase() && index > 0 {
            name.push('_');
        }
        name.extend(character.to_lowercase());
    }
    name
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct CatalogEntry {
    pub name: &'static str,
    pub durable: bool,
}

macro_rules! firehose {
    ($ty:ident, $name:expr) => {
        impl $crate::events::EventKind for $ty {
            const NAME: &'static str = $name;
            const DURABLE: bool = false;
        }
    };
    ($ty:ident, $name:expr, sent_to_other_instances = false) => {
        impl $crate::events::EventKind for $ty {
            const NAME: &'static str = $name;
            const DURABLE: bool = false;
            const SENT_TO_OTHER_INSTANCES: bool = false;
        }
    };
}
pub(crate) use firehose;

macro_rules! events {
    ($($variant:ident($ty:ty)),* $(,)?) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        pub enum Event {
            $($variant($ty)),*
        }

        impl Event {
            pub fn name(&self) -> Cow<'static, str> {
                match self { $(Event::$variant(e) => e.name()),* }
            }

            pub fn durable(&self) -> bool {
                match self { $(Event::$variant(_) => <$ty as EventKind>::DURABLE),* }
            }

            pub fn sent_to_other_instances(&self) -> bool {
                match self { $(Event::$variant(_) => <$ty as EventKind>::SENT_TO_OTHER_INSTANCES),* }
            }

            pub fn owner(&self) -> EventOwner {
                match self { $(Event::$variant(e) => e.owner()),* }
            }

            pub fn key(&self) -> Option<String> {
                match self { $(Event::$variant(e) => e.key()),* }
            }

            pub fn personal(&self) -> bool {
                match self { $(Event::$variant(e) => e.personal()),* }
            }

            pub fn content(&self) -> serde_json::Value {
                match self {
                    $(Event::$variant(e) => {
                        let mut content = serde_json::to_value(e).unwrap_or_default();
                        if let (Some(status_name), Some(fields)) =
                            (e.status_name(), content.as_object_mut())
                        {
                            fields.insert("status_name".into(), status_name.into());
                        }
                        content
                    }),*
                }
            }

            pub fn catalog() -> Vec<CatalogEntry> {
                let mut entries = Vec::new();
                $(
                    for name in <$ty as EventKind>::NAMES {
                        entries.push(CatalogEntry { name, durable: <$ty as EventKind>::DURABLE });
                    }
                )*
                entries
            }
        }

        $(impl From<$ty> for Event {
            fn from(e: $ty) -> Self {
                Event::$variant(e)
            }
        })*
    };
}

events! {
    BuildStatusChanged(build::StatusChanged),
    BuildReported(build::Reported),
    BuildProgress(build::Progress),
    ExecJobReported(exec_job::Reported),
    EvaluationReported(evaluation::Reported),
    EvaluationProgress(evaluation::Progress),
    EvaluationActivity(evaluation::Activity),
    ForkPullRequestApprovalReported(fork_pull_request_approval_events::Reported),
    GraphRecorded(graph::Recorded),
    GraphNarCommitted(graph::NarCommitted),
    GraphTransitioned(graph::Transitioned),
    GraphRequeued(graph::Requeued),
    GraphDemoted(graph::Demoted),
    GraphCollected(graph::Collected),
    GraphStartableSetChanged(graph::StartableSetChanged),
    WorkerConnected(worker::Connected),
    WorkerDisconnected(worker::Disconnected),
    WorkerJobDispatched(worker::JobDispatched),
    WorkerQueueDepth(worker::QueueDepth),
    WorkerDemand(worker_demand::WorkerDemand),
    Proto(proto::Message),
    CacheChanged(cache::Changed),
    CacheNarFetched(cache::NarFetched),
    CacheNarinfoServed(cache::NarinfoServed),
    CacheNarSigned(cache::NarSigned),
    GcSwept(gc::Swept),
    GcDeepFinished(gc::DeepFinished),
    Audit(audit::Audited),
    WebhookPing(webhook::Ping),
    VmStateChanged(vm::StateChanged),
    MissedEventsNotice(access_recheck::MissedEventsNotice),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalog_names_are_unique() {
        let catalog = Event::catalog();
        let names: HashSet<_> = catalog.iter().map(|e| e.name).collect();
        assert_eq!(names.len(), catalog.len());
    }

    #[test]
    fn job_status_event_json_has_readable_status_name() {
        use gradient_entity::{
            build::BuildStatus, evaluation::EvaluationStatus, exec_job::ExecJobStatus,
        };

        let build = Event::from(build::Reported {
            status: i16::from(BuildStatus::FailedPermanent),
            ..Default::default()
        });
        let changed = Event::from(build::StatusChanged {
            build_id: Default::default(),
            derivation_build: Default::default(),
            evaluation_id: Default::default(),
            status: i16::from(BuildStatus::Queued),
        });
        let evaluation = Event::from(evaluation::Reported {
            status: i16::from(EvaluationStatus::Building),
            ..Default::default()
        });
        let exec_job = Event::from(exec_job::Reported {
            status: i16::from(ExecJobStatus::Running),
            ..Default::default()
        });

        assert_eq!(build.content()["status"], 4);
        assert_eq!(build.content()["status_name"], "failed_permanent");
        assert_eq!(changed.content()["status_name"], "queued");
        assert_eq!(evaluation.content()["status_name"], "building");
        assert_eq!(exec_job.content()["status_name"], "running");
    }

    #[test]
    fn only_proto_traffic_and_per_path_or_per_instance_events_stay_on_this_instance() {
        let cache = CacheId::now_v7();
        let local: Vec<Event> = vec![
            proto::Message {
                direction: proto::Direction::Client,
                worker_id: "w".into(),
                message: "NarPush".into(),
                job_id: None,
                len: None,
            }
            .into(),
            cache::NarinfoServed {
                cache,
                hash: "h".into(),
                hit: true,
            }
            .into(),
            cache::NarFetched {
                cache,
                hash: "h".into(),
                size: 1,
            }
            .into(),
            cache::NarSigned {
                cache,
                hash: "h".into(),
            }
            .into(),
            graph::NarCommitted {
                cached_path: Default::default(),
                created: true,
            }
            .into(),
            worker::QueueDepth {
                workers: 1,
                pending: 0,
                active: 0,
            }
            .into(),
            access_recheck::MissedEventsNotice {}.into(),
        ];
        let shared: Vec<Event> = vec![
            build::Reported::default().into(),
            cache::Changed {}.into(),
            graph::StartableSetChanged {
                entered: vec![crate::ids::DerivationId::now_v7()],
                left: vec![crate::ids::DerivationId::now_v7()],
            }
            .into(),
            audit::Audited {
                action: audit::Action::ApiKeyRevoke,
                user: Some(crate::ids::UserId::now_v7()),
                owner: EventOwner::project(ProjectId::now_v7()),
                metadata: Some(serde_json::json!({ "name": "key" })),
            }
            .into(),
            build::Progress {
                derivation_build: Default::default(),
                progress: build::BuildProgress {
                    phase: build::BuildProgressPhase::Upload,
                    bytes_done: 1,
                    bytes_total: Some(2),
                    paths_done: 0,
                    paths_total: None,
                },
            }
            .into(),
        ];

        assert!(local.iter().all(|event| !event.sent_to_other_instances()));
        assert!(shared.iter().all(Event::sent_to_other_instances));
        for event in shared {
            let stored = serde_json::to_value(&event).unwrap();
            assert_eq!(serde_json::from_value::<Event>(stored).unwrap(), event);
        }
    }

    #[test]
    fn event_with_unknown_or_missing_status_has_no_status_name_in_json_content() {
        let unknown = Event::from(build::Reported {
            status: 99,
            ..Default::default()
        });
        let without_status = Event::from(cache::Changed {});

        assert!(unknown.content().get("status_name").is_none());
        assert!(without_status.content().get("status_name").is_none());
    }
}
