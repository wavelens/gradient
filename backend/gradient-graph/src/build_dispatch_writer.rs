/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_db::DbContext;
use gradient_types::ids::WorkerConnectionId;
use gradient_types::{DerivationBuildId, DerivationId};
use gradient_util::supervision::SupervisorHealth;
use ractor::{Actor, ActorProcessingErr, ActorRef};

use crate::messages::{BatchClaimResult, BuildClaim};
use crate::writer::{
    NAR_COMMIT_BUDGET, QueuedClaim, Reply, TransactionBuildWork,
    write_queued_build_work_in_one_transaction_and_reply,
};

pub enum BuildDispatchMsg {
    ClaimBuildBatch {
        worker_id: String,
        connection: WorkerConnectionId,
        claims: Vec<BuildClaim>,
        reply: Reply<BatchClaimResult>,
    },
    MarkReadyBuilds {
        shared_builds: Vec<DerivationBuildId>,
        closure_sizes: Vec<(DerivationId, i64)>,
    },
    CommitBuildClaims,
}

pub(crate) struct BuildDispatchWriterArgs {
    pub(crate) ctx: DbContext,
    pub(crate) health: Option<Arc<SupervisorHealth>>,
}

pub(crate) struct BuildDispatchWriterState {
    ctx: DbContext,
    health: Option<Arc<SupervisorHealth>>,
    work: TransactionBuildWork,
    claim_replies: Vec<Reply<BatchClaimResult>>,
    self_message_queued: bool,
}

pub(crate) struct BuildDispatchWriter;

impl Actor for BuildDispatchWriter {
    type Msg = BuildDispatchMsg;
    type State = BuildDispatchWriterState;
    type Arguments = BuildDispatchWriterArgs;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(BuildDispatchWriterState {
            ctx: args.ctx,
            health: args.health,
            work: TransactionBuildWork::default(),
            claim_replies: Vec::new(),
            self_message_queued: false,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        handle_build_dispatch_message(myself, msg, st).await;
        Ok(())
    }
}

#[inline(never)]
fn handle_build_dispatch_message(
    myself: ActorRef<BuildDispatchMsg>,
    msg: BuildDispatchMsg,
    st: &mut BuildDispatchWriterState,
) -> BoxFuture<'_, ()> {
    async move {
        match msg {
            BuildDispatchMsg::ClaimBuildBatch {
                worker_id,
                connection,
                claims,
                reply,
            } => {
                st.work.claims.push(QueuedClaim {
                    worker_id,
                    connection,
                    claims,
                });
                st.claim_replies.push(reply);
                queue_claims(&myself, st).await;
            }
            BuildDispatchMsg::MarkReadyBuilds {
                shared_builds,
                closure_sizes,
            } => {
                st.work.shared_build_ids.extend(shared_builds);
                st.work.derivation_closure_sizes.extend(closure_sizes);
                queue_claims(&myself, st).await;
            }
            BuildDispatchMsg::CommitBuildClaims => {
                st.self_message_queued = false;
                commit_queued_build_work(st).await;
            }
        }
    }
    .boxed()
}

async fn queue_claims(myself: &ActorRef<BuildDispatchMsg>, st: &mut BuildDispatchWriterState) {
    if st.work.claims.len() >= NAR_COMMIT_BUDGET {
        commit_queued_build_work(st).await;
    } else if !st.self_message_queued {
        st.self_message_queued = true;
        let _ = myself.send_message(BuildDispatchMsg::CommitBuildClaims);
    }
}

async fn commit_queued_build_work(st: &mut BuildDispatchWriterState) {
    write_queued_build_work_in_one_transaction_and_reply(
        &st.ctx,
        st.health.as_deref(),
        std::mem::take(&mut st.work),
        std::mem::take(&mut st.claim_replies),
    )
    .await;
}
