/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use gradient_scheduler::Scheduler;
use gradient_scheduler::actor::CALL_TIMEOUT;
use gradient_types::ids::WorkerConnectionId;
use gradient_util::shutdown::Shutdown;
use gradient_util::supervision::{ChildCtx, ChildSpec};
use ractor::rpc::CallResult;
use ractor::{Actor, ActorId, ActorProcessingErr, ActorRef, RpcReplyPort, SupervisionEvent};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::session_actor::{SessionActor, SessionArgs, SessionMsg};

pub type AttachedSession = (ActorRef<SessionMsg>, JoinHandle<()>);

pub enum SessionsMsg {
    Attach(
        Box<SessionArgs>,
        RpcReplyPort<Result<AttachedSession, String>>,
    ),
    GetRunningSessions(String, RpcReplyPort<Vec<ActorRef<SessionMsg>>>),
    Reattach,
}

pub struct SessionsHandle {
    actor: ArcSwapOption<ActorRef<SessionsMsg>>,
}

impl SessionsHandle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            actor: ArcSwapOption::empty(),
        })
    }

    pub fn child_spec(self: &Arc<Self>, scheduler: Arc<Scheduler>) -> ChildSpec {
        let handle = Arc::clone(self);
        ChildSpec::Custom {
            stop_last: false,
            name: "sessions",
            spawn: Arc::new(move |ctx: ChildCtx| {
                let handle = Arc::clone(&handle);
                let scheduler = Arc::clone(&scheduler);
                Box::pin(async move {
                    let args = SessionsArgs {
                        shutdown: scheduler.db.shutdown.clone(),
                        scheduler,
                    };
                    let (actor, _) = Actor::spawn_linked(None, Sessions, args, ctx.parent).await?;
                    handle.actor.store(Some(Arc::new(actor.clone())));
                    Ok(actor.get_cell())
                })
            }),
        }
    }

    pub async fn attach(&self, args: SessionArgs) -> Result<AttachedSession, String> {
        let Some(actor) = self.actor.load_full() else {
            return Err("sessions supervisor not running".into());
        };

        match actor
            .call(
                |reply| SessionsMsg::Attach(Box::new(args), reply),
                Some(CALL_TIMEOUT),
            )
            .await
        {
            Ok(CallResult::Success(result)) => result,
            Ok(CallResult::Timeout) => Err("sessions supervisor timed out".into()),
            Ok(CallResult::SenderError) => Err("sessions supervisor dropped the reply".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn stop_worker_sessions(&self, worker_id: &str) {
        let Some(actor) = self.actor.load_full() else {
            return;
        };
        let running = actor
            .call(
                |reply| SessionsMsg::GetRunningSessions(worker_id.to_owned(), reply),
                Some(CALL_TIMEOUT),
            )
            .await;
        let Ok(CallResult::Success(running)) = running else {
            return;
        };
        for session in running {
            warn!(%worker_id, "A worker logged in with the ID of a worker still connected. The server ended the old session. Many messages like this one point to two machines with the same worker ID.");
            session.stop(Some("the worker logged in again".into()));
            if let Err(error) = session.wait(Some(CALL_TIMEOUT)).await {
                warn!(%worker_id, %error, "The old session of the worker did not end in time.");
            }
        }
    }
}

pub struct Sessions;

pub struct SessionsArgs {
    pub scheduler: Arc<Scheduler>,
    pub shutdown: Shutdown,
}

pub struct SessionsState {
    scheduler: Arc<Scheduler>,
    live: HashMap<ActorId, (String, Option<WorkerConnectionId>, ActorRef<SessionMsg>)>,
    core_watch: JoinHandle<()>,
}

impl Actor for Sessions {
    type Msg = SessionsMsg;
    type State = SessionsState;
    type Arguments = SessionsArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut cores = args.scheduler.core_changes();
        let core_watch = args.shutdown.spawn(async move {
            while cores.changed().await.is_ok() {
                if cores.borrow_and_update().is_some()
                    && myself.send_message(SessionsMsg::Reattach).is_err()
                {
                    return;
                }
            }
        });

        Ok(SessionsState {
            scheduler: args.scheduler,
            live: HashMap::new(),
            core_watch,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            SessionsMsg::Attach(args, reply) => {
                let peer_id = args.peer_id.clone();
                let result =
                    match Actor::spawn_linked(None, SessionActor, *args, myself.get_cell()).await {
                        Ok((actor, join)) => {
                            let connection = st.scheduler.current_worker_connection_id(&peer_id);
                            st.live
                                .insert(actor.get_id(), (peer_id, connection, actor.clone()));
                            Ok((actor, join))
                        }
                        Err(e) => Err(e.to_string()),
                    };
                let _ = reply.send(result);
            }
            SessionsMsg::GetRunningSessions(worker_id, reply) => {
                let running = st
                    .live
                    .values()
                    .filter(|(peer_id, _, _)| *peer_id == worker_id)
                    .map(|(_, _, actor)| actor.clone())
                    .collect();
                let _ = reply.send(running);
            }
            SessionsMsg::Reattach => {
                info!(
                    sessions = st.live.len(),
                    "scheduler core republished; re-registering sessions"
                );
                for (_, _, actor) in st.live.values() {
                    let _ = actor.send_message(SessionMsg::Reattach);
                }
            }
        }

        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        evt: SupervisionEvent,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let (cell, failed) = match evt {
            SupervisionEvent::ActorFailed(cell, err) => {
                warn!(error = %err, "session actor panicked");
                (cell, true)
            }
            SupervisionEvent::ActorTerminated(cell, _, _) => (cell, false),
            _ => return Ok(()),
        };
        if let Some((peer_id, connection, _)) = st.live.remove(&cell.get_id())
            && failed
        {
            st.scheduler
                .unregister_worker_if_current(&peer_id, connection)
                .await;
        }

        Ok(())
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        st.core_watch.abort();
        info!(sessions = st.live.len(), "closing sessions");
        // Ractor kills children still running once this returns, which skips their `post_stop`.
        myself
            .stop_children_and_wait(Some("shutdown".into()), Some(CALL_TIMEOUT))
            .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use gradient_fixtures::database::TestDatabase;
    use gradient_test_support::prelude::*;
    use gradient_wire::types::GradientCapabilities;
    use ractor::{ActorCell, ActorStatus};
    use sea_orm::{ConnectionTrait, TransactionTrait};

    use super::super::SessionHandles;
    use super::super::session_actor::tests::connected_pair;
    use super::super::session_authorization::HandshakeProof;
    use super::super::socket::ProtoSocket;
    use super::*;

    async fn wait_for_session_running(session: &ActorCell) {
        tokio::time::timeout(CALL_TIMEOUT, async {
            while session.get_status() < ActorStatus::Running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the session starts");
    }

    #[tokio::test]
    async fn stopping_the_sessions_of_a_worker_lets_it_attach_again() {
        let db = TestDatabase::create().await;
        let state = test_state(db.connection());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let args = SessionsArgs {
            scheduler: Arc::clone(&scheduler),
            shutdown: state.shutdown.clone(),
        };
        let (actor, _) = Actor::spawn(None, Sessions, args).await.unwrap();
        let sessions = SessionsHandle {
            actor: ArcSwapOption::from_pointee(actor),
        };
        let session_of_w1 = |socket: ProtoSocket| SessionArgs {
            peer_id: "w1".into(),
            handles: SessionHandles::from_state(&state),
            scheduler: Arc::clone(&scheduler),
            socket,
            advertised_capabilities: GradientCapabilities::default(),
            capabilities: GradientCapabilities::default(),
            authorized_peers: HashSet::new(),
            proof: HandshakeProof::WorkerDialed {
                proven_peer_token_hashes: Vec::new(),
            },
        };
        let (old_socket, _old_client) = connected_pair().await;
        let (new_socket, _new_client) = connected_pair().await;
        let (old, _) = sessions.attach(session_of_w1(old_socket)).await.unwrap();
        wait_for_session_running(&old).await;

        sessions.stop_worker_sessions("w2").await;
        assert_eq!(old.get_status(), ActorStatus::Running);
        assert!(scheduler.is_worker_connected("w1").await);

        sessions.stop_worker_sessions("w1").await;
        assert_eq!(old.get_status(), ActorStatus::Stopped);
        assert!(!scheduler.is_worker_connected("w1").await);

        let (new, _) = sessions.attach(session_of_w1(new_socket)).await.unwrap();
        assert!(scheduler.is_worker_connected("w1").await);
        wait_for_session_running(&new).await;
        assert_eq!(new.get_status(), ActorStatus::Running);

        let lock = db.connection().begin().await.unwrap();
        lock.execute_unprepared("LOCK TABLE worker_connection IN EXCLUSIVE MODE")
            .await
            .unwrap();
        new.stop(None);
        let release_lock = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(new.get_status(), ActorStatus::Stopping);
            lock.rollback().await.unwrap();
        };
        tokio::join!(sessions.stop_worker_sessions("w1"), release_lock);
        assert_eq!(new.get_status(), ActorStatus::Stopped);
        assert!(!scheduler.is_worker_connected("w1").await);
        db.finish().await;
    }
}
