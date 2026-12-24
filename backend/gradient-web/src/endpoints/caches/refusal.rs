/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{ErrorCode, WebResult};
use crate::permissions::CachePermission;
use crate::refusal::{Refusal, RefusalStatus};
use crate::scope::UserOrApiKey;
use gradient_core::ServerState;
use gradient_db::caches::capacity::UPLOAD_STORAGE_LIMIT_ERROR;
use gradient_db::caches::upload_capacity::{StorageLimits, UploadRefusalReason, UploadReservation};
use gradient_types::MCache;
use gradient_util::upstream_cache_credential::UpstreamCacheCredentialError;

pub(crate) fn ensure_cache_enabled(cache: MCache) -> WebResult<MCache> {
    if cache.active {
        Ok(cache)
    } else {
        Err(CacheRefusal::CacheDisabled.into())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CacheRefusal {
    #[error("Authentication required to access this cache")]
    AuthenticationRequired,
    #[error("Downloads from this cache need the \"{}\" permission.", CachePermission::ReadStore.permission_label())]
    ReadCachePermissionRequired,
    #[error("Signature not yet computed")]
    SignaturePending,
    #[error("{0} not recorded")]
    NotRecorded(&'static str),
    #[error("Cache is disabled")]
    CacheDisabled,
    #[error("Anonymous cache access is disabled.")]
    AnonymousAccessDisabled,
    #[error("Server is at connection capacity; retry later.")]
    ConnectionCapacityReached,
    #[error("Too many connections from your IP; retry later.")]
    TooManyConnectionsFromIp,
    #[error("missing ?hash=")]
    MissingHashQuery,
    #[error("max_storage_gb must be 0 (unlimited) or between 1 and 2147483647")]
    MaxStorageOutOfRange,
    #[error("Substituter URL is required.")]
    UpstreamUrlRequired,
    #[error("Invalid upstream cache URL: {0}")]
    UpstreamCacheUrlInvalid(String),
    #[error("Use only files under `nar/` for upstream NAR paths.")]
    InvalidNarFilePath,
    #[error("A public key is required for this upstream cache.")]
    PublicKeyRequired,
    #[error(
        "An API key requires an https:// upstream URL so the key is not transmitted in cleartext."
    )]
    ApiKeyOverCleartext,
    #[error("Place the user name and password in `credential`, not in the upstream URL.")]
    UpstreamCacheUrlContainsCredentials,
    #[error("An upstream URL can't contain a query. Send the token in `credential`.")]
    CacheUrlContainsQueryString,
    #[error(
        "Credentials need an https:// upstream URL. URLs without https:// send them in plaintext."
    )]
    UpstreamCacheCredentialSentOverPlainHttp,
    #[error("{0}")]
    InvalidUpstreamCacheCredential(#[from] UpstreamCacheCredentialError),
    #[error(
        "Send the credentials again, or remove them with `{{\"scheme\": \"none\"}}`, if the upstream URL moves to another scheme, host, or port."
    )]
    StoredCredentialWouldBeSentToNewUpstreamCacheHost,
    #[error("Remote cache name is required for a Gradient Proto upstream.")]
    RemoteCacheNameRequired,
    #[error("Remote cache name is invalid.")]
    RemoteCacheNameInvalid,
    #[error("Remote cache name may only contain letters, digits, '-', '_', and '.'.")]
    RemoteCacheNameBadCharacters,
    #[error(
        "Can't delete the cache. {count} subscribed projects belong to other owners. An admin of each project needs to unsubscribe first."
    )]
    SubscribedProjectsNotAdministered { count: usize },
    #[error("A cache cannot be its own upstream")]
    CacheIsOwnUpstream,
    #[error("This endpoint tests external upstream caches only.")]
    UpstreamNotExternal,
    #[error(
        "The Gradient Proto upstream cache can accept an API key only as `bearer` credentials."
    )]
    BasicCredentialOnUpstreamCache,
    #[error(
        "Only an HTTP upstream cache without credentials can use `never_copy_to_cache`. Remove the credential first, or turn `never_copy_to_cache` off."
    )]
    NeverCopyUpstreamNeedsPlainHttpWithoutCredentials,
    #[error("{0}")]
    MultipartFieldUnreadable(String),
    #[error("invalid narinfo JSON: {reason}")]
    InvalidNarinfoJson { reason: String },
    #[error("missing {0} part")]
    MissingPart(&'static str),
    #[error("nar size mismatch: declared {declared} bytes, got {got}")]
    UploadedNarSizeMismatch { declared: i64, got: u64 },
    #[error("nar size mismatch: declared {declared} bytes, staged {staged}")]
    StagedNarSizeMismatch { declared: i64, staged: u64 },
    #[error("nar content verification failed: {reason}")]
    NarVerificationFailed { reason: String },
    #[error("nar exceeds max upload size of {max} bytes")]
    NarTooLarge { max: u64 },
    #[error("The NAR is larger than {max} bytes after unpacking.")]
    DeclaredNarTooLarge { max: u64 },
    #[error("The NAR file in the upstream cache is larger than {max} bytes.")]
    UpstreamNarTooLarge { max: u64 },
    #[error("The approved mode can't grant more access rights than the project requested.")]
    GrantedModeHasMoreAccessThanRequested,
    #[error(
        "Too many hashes: one request can contain up to {}.",
        gradient_api_types::MAX_HASHES_PER_MISSING_REQUEST
    )]
    TooManyHashes,
    #[error("invalid store hash")]
    InvalidStoreHash,
    #[error("The store hash in the URL doesn't match the store path in the narinfo.")]
    UrlPathStoreHashNarInfoStorePathHashMismatch,
    #[error("Keep `file_size` and `nar_size` non-negative.")]
    NegativeNarInfoSize,
    #[error(
        "This account reached the maximum number of caches. Ask an administrator to raise the limit."
    )]
    CacheLimitReached,
    #[error(
        "This cache reached the maximum number of upstream caches ({}). Delete an upstream cache before adding another.",
        gradient_db::caches::upstream::MAX_UPSTREAM_CACHE_COUNT
    )]
    MaximumUpstreamCacheCountReached,
    #[error(
        "Cache {cache} has no free space for an upload of {declared} bytes and 10 MiB of headroom within the storage limit of the cache or instance. Delete stored paths before the upload, or raise the storage limit."
    )]
    CacheStorageLimitReachedForUpload { cache: String, declared: u64 },
    #[error("{UPLOAD_STORAGE_LIMIT_ERROR}")]
    UploadStorageLimitReachedForUser,
    #[error(
        "This cache already has a signed copy of {store_path} with other content. Delete that copy from the cache before the upload."
    )]
    SignedCopyDiffers { store_path: String },
    #[error(
        "References in {store_path} include {reference}, but this cache doesn't contain {reference}. Upload {reference} first."
    )]
    ReferencedPathNotStored {
        store_path: String,
        reference: String,
    },
}

pub(crate) async fn try_reserve_upload_bytes(
    state: &ServerState,
    cache: &MCache,
    uploader: &UserOrApiKey,
    declared: u64,
) -> WebResult<UploadReservation> {
    let user = match uploader {
        UserOrApiKey::User(user) => user.id,
        UserOrApiKey::ApiKey(_) => cache.created_by,
    };
    let limits = StorageLimits {
        instance_gb: state.config.cache.max_storage_gb,
        user_gb: state.config.cache.max_user_storage_gb,
    };
    let reserved = state
        .memory
        .upload_capacity
        .reserve_upload(
            &state.web_db,
            &state.wake,
            limits,
            std::slice::from_ref(cache),
            user,
            declared,
        )
        .await?;
    reserved.map_err(|reason| {
        match reason {
            UploadRefusalReason::UserLimitReached => CacheRefusal::UploadStorageLimitReachedForUser,
            UploadRefusalReason::CachesFull(_) => CacheRefusal::CacheStorageLimitReachedForUpload {
                cache: cache.name.clone(),
                declared,
            },
        }
        .into()
    })
}

impl Refusal for CacheRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::AuthenticationRequired | Self::ReadCachePermissionRequired => {
                RefusalStatus::Unauthorized
            }
            Self::AnonymousAccessDisabled
            | Self::CacheLimitReached
            | Self::MaximumUpstreamCacheCountReached => RefusalStatus::Forbidden,
            Self::SignaturePending | Self::NotRecorded(_) => RefusalStatus::NotFound,
            Self::NarTooLarge { .. } | Self::DeclaredNarTooLarge { .. } => {
                RefusalStatus::PayloadTooLarge
            }
            Self::UpstreamNarTooLarge { .. } => RefusalStatus::BadGateway,
            Self::CacheStorageLimitReachedForUpload { .. }
            | Self::UploadStorageLimitReachedForUser
            | Self::SubscribedProjectsNotAdministered { .. }
            | Self::SignedCopyDiffers { .. }
            | Self::ReferencedPathNotStored { .. } => RefusalStatus::Conflict,
            Self::ConnectionCapacityReached | Self::TooManyConnectionsFromIp => {
                RefusalStatus::ServiceUnavailable
            }
            Self::CacheDisabled
            | Self::MissingHashQuery
            | Self::TooManyHashes
            | Self::MaxStorageOutOfRange
            | Self::UpstreamUrlRequired
            | Self::UpstreamCacheUrlInvalid(_)
            | Self::InvalidNarFilePath
            | Self::PublicKeyRequired
            | Self::ApiKeyOverCleartext
            | Self::UpstreamCacheUrlContainsCredentials
            | Self::CacheUrlContainsQueryString
            | Self::UpstreamCacheCredentialSentOverPlainHttp
            | Self::InvalidUpstreamCacheCredential(_)
            | Self::StoredCredentialWouldBeSentToNewUpstreamCacheHost
            | Self::RemoteCacheNameRequired
            | Self::RemoteCacheNameInvalid
            | Self::RemoteCacheNameBadCharacters
            | Self::CacheIsOwnUpstream
            | Self::UpstreamNotExternal
            | Self::BasicCredentialOnUpstreamCache
            | Self::NeverCopyUpstreamNeedsPlainHttpWithoutCredentials
            | Self::MultipartFieldUnreadable(_)
            | Self::InvalidNarinfoJson { .. }
            | Self::MissingPart(_)
            | Self::UploadedNarSizeMismatch { .. }
            | Self::StagedNarSizeMismatch { .. }
            | Self::NarVerificationFailed { .. }
            | Self::GrantedModeHasMoreAccessThanRequested
            | Self::InvalidStoreHash
            | Self::UrlPathStoreHashNarInfoStorePathHashMismatch
            | Self::NegativeNarInfoSize => RefusalStatus::BadRequest,
        }
    }

    fn code(&self) -> ErrorCode {
        match self {
            Self::MultipartFieldUnreadable(_)
            | Self::InvalidNarinfoJson { .. }
            | Self::MissingPart(_)
            | Self::UploadedNarSizeMismatch { .. }
            | Self::StagedNarSizeMismatch { .. }
            | Self::NarVerificationFailed { .. }
            | Self::GrantedModeHasMoreAccessThanRequested
            | Self::InvalidStoreHash
            | Self::UrlPathStoreHashNarInfoStorePathHashMismatch
            | Self::NegativeNarInfoSize => ErrorCode::INPUT_VALIDATION,
            Self::CacheLimitReached => ErrorCode::CACHE_LIMIT_REACHED,
            other => other.status().default_code(),
        }
    }

    fn missing_permission_wire_names(&self) -> Vec<&'static str> {
        match self {
            Self::ReadCachePermissionRequired => vec![CachePermission::ReadStore.as_wire_name()],
            _ => Vec::new(),
        }
    }
}
