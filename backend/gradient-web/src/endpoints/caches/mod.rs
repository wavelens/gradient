/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod admit;
pub mod api_keys;
pub(crate) mod binary_cache_browser_redirect;
pub mod build_log;
pub(crate) mod debuginfo;
mod helpers;
pub(crate) mod keys;
pub(crate) mod management;
pub(crate) mod nar;
pub(crate) mod narinfo;
pub(crate) mod narlist;
pub(crate) mod nars;
pub(crate) mod proto;
pub(crate) mod realisation;
mod refusal;
pub(crate) mod serve;
pub mod subscriptions;
pub(crate) mod upload;
pub(crate) mod upstream_caches;

pub use self::build_log::log;
pub use self::debuginfo::debuginfo;
pub(crate) use self::helpers::{cache_client_ip, remove_unused_client_networks};
pub use self::keys::{get_cache_key, get_cache_public_key};
pub use self::management::{
    delete_cache, delete_cache_active, delete_cache_public, get, get_cache,
    get_cache_name_available, get_public_caches, patch_cache, post_cache_active, post_cache_public,
    put,
};
pub use self::nar::{nar, upstream_nar};
pub use self::narinfo::{cache_root, gradient_cache_info, nix_cache_info, path};
pub use self::narlist::ls;
pub use self::nars::{
    available as nars_available, delete as nars_delete, list as nars_list, show as nars_show,
    stats as nars_stats,
};
pub use self::proto::cache_proto;
pub use self::serve::serve;
pub use self::upload::{NarUploadForm, nar_chunk, nar_finalize, nar_verify, nars_upload};
pub use self::upstream_caches::{
    delete_cache_upstream, get_upstream_caches, patch_cache_upstream,
    post_cache_upstream_gradient_check, post_cache_upstream_test, put_cache_upstream,
};
