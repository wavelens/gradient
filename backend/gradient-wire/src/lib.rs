/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

extern crate self as gradient_wire;

pub mod auth;
pub mod build_output_metadata;
pub mod cached_path_info;
pub mod client;
pub mod codec;
pub mod constants;
pub mod content_addressed_store_path_from_name_address_references;
pub mod error;
mod exec;
pub mod guest;
pub mod host_resource_project_access;
pub mod limiter;
pub mod messages;
pub mod nar_content_address;
mod port_ranges;
pub mod rejection;
pub mod schema;
pub mod server;
pub mod session;
pub mod traits;
pub mod transport;
pub mod types;
pub mod worker_store_path_bloom_filter;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;

pub use self::build_output_metadata::BuildOutputMetadata;
pub use self::cached_path_info::CachedPathInfo;
pub use self::error::HandshakeError;
pub use self::limiter::{PerIpLimiter, ProtoLimiter};
pub use self::messages::{
    CACHE_FULL_REPORT_SINCE, ClientMessage, EVAL_RESULT_WINDOW, JOB_COMPUTE_SINCE,
    JOB_LIMITS_SINCE, JOB_PROXY_WORKERS_TOTALS_SINCE, MAX_NAR_SIZE_IN_MULTI_NAR,
    MAX_PROTO_BATCH_BYTES, MAX_UNSAVED_EVAL_RESULT_BYTES, MIN_WORKER_PROTO_VERSION,
    NAR_BATCH_REQUEST_NUMBER_SINCE, NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE, PAUSE_JOB_LOG_SINCE,
    PROTO_VERSIONS, SBOM_COLLECTION_SINCE, STOP_JOB_AT_PHASE_END_SINCE, ServerMessage,
    chunk_by_encoded_size,
};
pub use self::rejection::Rejection;
pub use self::session::frame::WireMessage;
