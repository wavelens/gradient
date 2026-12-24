/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::disallowed_methods,
    reason = "This module is the only place in gradient-web for Argon2 calls."
)]

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::Extension;
use axum::extract::FromRequestParts;
use axum::extract::rejection::ExtensionRejection;
use axum::http::request::Parts;
use gradient_core::ServerState;
use gradient_types::ids::UserId;
use password_auth::{generate_hash, verify_password};
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::authorization::{cookie_value, sign_claims, verify_claims};
use crate::client_ip::{
    rate_limit_key_for_client_ip, read_tcp_peer_ip_from_extensions, resolve_client_ip,
};
use crate::error::{WebError, WebResult};
use gradient_util::net::rate_limit_key_for_client_ip;

const WRONG_PASSWORD_ATTEMPTS_BEFORE_WAIT: u32 = 5;
const ACCOUNT_WRONG_ATTEMPTS_BEFORE_WAIT: u32 = 200;
const SIGN_IN_COOKIE_NAME: &str = "password_sign_in_browser";
const SIGN_IN_COOKIE_LIFETIME: chrono::Duration = chrono::Duration::days(365);
const MAX_WAIT_BETWEEN_PASSWORD_ATTEMPTS_SECONDS: u64 = 15 * 60;
const WRONG_PASSWORD_ENTRY_MAX_AGE_MILLISECONDS: u64 = 24 * 60 * 60 * 1000;
const PASSWORD_HASH_SLOT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

static PASSWORD_HASH_FOR_MISSING_OR_PASSWORDLESS_ACCOUNT: LazyLock<String> =
    LazyLock::new(|| generate_hash(Alphanumeric.sample_string(&mut rand::rng(), 32)));

fn global_argon2_password_hashing_semaphore_permit_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2))
}

static ARGON2_PASSWORD_HASH_JOB_SEMAPHORE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    Arc::new(Semaphore::new(
        global_argon2_password_hashing_semaphore_permit_count(),
    ))
});

async fn wait_for_hash_slot_with_semaphore(
    semaphore: Arc<Semaphore>,
) -> WebResult<OwnedSemaphorePermit> {
    Ok(
        tokio::time::timeout(PASSWORD_HASH_SLOT_WAIT_TIMEOUT, semaphore.acquire_owned())
            .await
            .map_err(|_| WebError::PasswordHashBusy {
                retry_after: PASSWORD_HASH_SLOT_WAIT_TIMEOUT,
            })?
            .context("semaphore for password hashing closed")?,
    )
}

pub(crate) async fn acquire_password_hashing_slot_with_five_second_timeout()
-> WebResult<OwnedSemaphorePermit> {
    wait_for_hash_slot_with_semaphore(Arc::clone(&ARGON2_PASSWORD_HASH_JOB_SEMAPHORE)).await
}

pub(crate) async fn compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit(
    password: String,
) -> WebResult<String> {
    let permit = acquire_password_hashing_slot_with_five_second_timeout().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        generate_hash(password)
    })
    .await
    .context("password hashing task failed")?)
}

pub(crate) async fn password_matches_account_hash_or_dummy_hash(
    permit: OwnedSemaphorePermit,
    password: String,
    stored_hash: Option<String>,
) -> WebResult<bool> {
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let matches = verify_password(
            &password,
            stored_hash
                .as_deref()
                .unwrap_or(&PASSWORD_HASH_FOR_MISSING_OR_PASSWORDLESS_ACCOUNT),
        )
        .is_ok();
        matches && stored_hash.is_some()
    })
    .await
    .context("password verification task failed")?)
}

fn wait_seconds_after_wrong_password_attempts(
    wrong_password_attempt_count: u32,
    attempts_before_wait: u32,
) -> u64 {
    match wrong_password_attempt_count.checked_sub(attempts_before_wait) {
        None => 0,
        Some(wrong_password_attempts_beyond_free_allowance) => 2_u64
            .checked_pow(wrong_password_attempts_beyond_free_allowance)
            .map_or(MAX_WAIT_BETWEEN_PASSWORD_ATTEMPTS_SECONDS, |seconds| {
                seconds.min(MAX_WAIT_BETWEEN_PASSWORD_ATTEMPTS_SECONDS)
            }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AttemptCounterKey {
    AccountClientNetworkAttempts(UserId, IpAddr),
    SignedInBrowser(UserId, Uuid),
    AllNetworksWithoutSignedInBrowsers(UserId),
}

impl AttemptCounterKey {
    fn attempts_before_wait(self) -> u32 {
        match self {
            Self::AccountClientNetworkAttempts(..) | Self::SignedInBrowser(..) => {
                WRONG_PASSWORD_ATTEMPTS_BEFORE_WAIT
            }
            Self::AllNetworksWithoutSignedInBrowsers(..) => ACCOUNT_WRONG_ATTEMPTS_BEFORE_WAIT,
        }
    }
}

struct WrongPasswordAttemptRecord {
    latest_password_attempt_sequence_number: u64,
    attempts_cleared_up_to_sequence_number: u64,
    last_wrong_password_attempt_instant: Instant,
}

impl WrongPasswordAttemptRecord {
    fn uncleared_password_attempt_count(&self) -> u32 {
        u32::try_from(
            self.latest_password_attempt_sequence_number
                - self.attempts_cleared_up_to_sequence_number,
        )
        .unwrap_or(u32::MAX)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RecordedPasswordAttempt {
    recorded_password_attempt_sequence_numbers: Vec<(AttemptCounterKey, u64)>,
}

#[derive(Default)]
struct SignInAttemptRecordsAndHighestIssuedSequenceNumber {
    wrong_attempt_records_by_key: HashMap<AttemptCounterKey, WrongPasswordAttemptRecord>,
    highest_issued_password_attempt_sequence_number: u64,
}

impl SignInAttemptRecordsAndHighestIssuedSequenceNumber {
    fn longest_remaining_wait(
        &self,
        counters: &[AttemptCounterKey],
        now: Instant,
    ) -> Option<Duration> {
        counters
            .iter()
            .filter_map(|counter| {
                let record = self.wrong_attempt_records_by_key.get(counter)?;
                Duration::from_secs(wait_seconds_after_wrong_password_attempts(
                    record.uncleared_password_attempt_count(),
                    counter.attempts_before_wait(),
                ))
                .checked_sub(
                    now.saturating_duration_since(record.last_wrong_password_attempt_instant),
                )
            })
            .filter(|remaining| !remaining.is_zero())
            .max()
    }

    fn record_password_attempt(
        &mut self,
        counters: &[AttemptCounterKey],
        now: Instant,
    ) -> RecordedPasswordAttempt {
        let recorded_password_attempt_sequence_numbers = counters
            .iter()
            .map(|counter| {
                let highest_issued = self.highest_issued_password_attempt_sequence_number;
                let record = self.wrong_attempt_records_by_key.entry(*counter).or_insert(
                    WrongPasswordAttemptRecord {
                        latest_password_attempt_sequence_number: highest_issued,
                        attempts_cleared_up_to_sequence_number: highest_issued,
                        last_wrong_password_attempt_instant: now,
                    },
                );
                record.latest_password_attempt_sequence_number += 1;
                record.last_wrong_password_attempt_instant = now;
                self.highest_issued_password_attempt_sequence_number =
                    highest_issued.max(record.latest_password_attempt_sequence_number);
                (*counter, record.latest_password_attempt_sequence_number)
            })
            .collect();
        RecordedPasswordAttempt {
            recorded_password_attempt_sequence_numbers,
        }
    }
}

#[derive(Default)]
pub(crate) struct WrongPasswordAttemptCountsAndLastAttemptTimesByCounterKey {
    sign_in_attempt_records_and_highest_issued_sequence_number:
        Mutex<SignInAttemptRecordsAndHighestIssuedSequenceNumber>,
}

impl WrongPasswordAttemptCountsAndLastAttemptTimesByCounterKey {
    /// Requests record an attempt under the lock for the wait check before the password check.
    /// Parallel requests can't all pass. Callers hold a hash slot first, so requests that return 503
    /// record nothing. Wrong passwords, errors and cancellations keep the record and count toward
    /// the wait. Correct passwords clear only the attempts up to their own. Later attempts still
    /// count toward the wait.
    fn check_wait_and_record_password_attempt(
        &self,
        counters: &[AttemptCounterKey],
        read_current_time: impl FnOnce() -> Instant,
    ) -> Result<RecordedPasswordAttempt, Duration> {
        let mut state = self.lock_sign_in_attempt_records();
        let now = read_current_time();
        match state.longest_remaining_wait(counters, now) {
            Some(remaining) => Err(remaining),
            None => Ok(state.record_password_attempt(counters, now)),
        }
    }

    pub(crate) fn remove_wrong_sign_in_attempts_through_recorded_attempt(
        &self,
        recorded_attempt: RecordedPasswordAttempt,
    ) {
        let mut state = self.lock_sign_in_attempt_records();
        for (counter, sequence_number) in
            recorded_attempt.recorded_password_attempt_sequence_numbers
        {
            let Entry::Occupied(mut occupied) = state.wrong_attempt_records_by_key.entry(counter)
            else {
                continue;
            };
            let record = occupied.get_mut();
            record.attempts_cleared_up_to_sequence_number = record
                .attempts_cleared_up_to_sequence_number
                .max(sequence_number);
            if record.uncleared_password_attempt_count() == 0 {
                occupied.remove();
            }
        }
    }

    pub(crate) fn remove_wrong_attempt_entries_older_than_24_hours(&self, now: Instant) {
        let mut state = self.lock_sign_in_attempt_records();
        let records = &mut state.wrong_attempt_records_by_key;
        records.retain(|_, record| {
            now.saturating_duration_since(record.last_wrong_password_attempt_instant)
                < Duration::from_millis(WRONG_PASSWORD_ENTRY_MAX_AGE_MILLISECONDS)
        });
        records.shrink_to_fit();
    }

    fn lock_sign_in_attempt_records(
        &self,
    ) -> std::sync::MutexGuard<'_, SignInAttemptRecordsAndHighestIssuedSequenceNumber> {
        self.sign_in_attempt_records_and_highest_issued_sequence_number
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Serialize, Deserialize)]
struct SignInCookieClaims {
    user_id: UserId,
    browser_id: Uuid,
    exp: i64,
}

pub(crate) struct PasswordAttemptLimit {
    counts: Arc<WrongPasswordAttemptCountsAndLastAttemptTimesByCounterKey>,
    client_network: IpAddr,
    sign_in_cookie_claims: Option<SignInCookieClaims>,
}

impl FromRequestParts<Arc<ServerState>> for PasswordAttemptLimit {
    type Rejection = ExtensionRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, Self::Rejection> {
        let Extension(counts) = Extension::from_request_parts(parts, state).await?;
        let client_ip = resolve_client_ip(
            &parts.headers,
            read_tcp_peer_ip_from_extensions(&parts.extensions),
            &state.config.network.trusted_proxies,
        );
        Ok(Self {
            counts,
            client_network: rate_limit_key_for_client_ip(client_ip),
            sign_in_cookie_claims: cookie_value(&parts.headers, SIGN_IN_COOKIE_NAME)
                .and_then(|token| verify_claims(&state.jwt_secret, token).ok()),
        })
    }
}

impl PasswordAttemptLimit {
    fn browser_id_from_earlier_sign_in(&self, user_id: UserId) -> Option<Uuid> {
        self.sign_in_cookie_claims
            .as_ref()
            .filter(|claims| claims.user_id == user_id)
            .map(|claims| claims.browser_id)
    }

    /// Browsers that signed in to the account earlier have their own counter. Attempts by strangers
    /// don't lock out such a browser. A stolen cookie doesn't allow unlimited attempts.
    fn counters(&self, user_id: UserId) -> Vec<AttemptCounterKey> {
        match self.browser_id_from_earlier_sign_in(user_id) {
            Some(browser_id) => vec![AttemptCounterKey::SignedInBrowser(user_id, browser_id)],
            None => vec![
                AttemptCounterKey::AccountClientNetworkAttempts(user_id, self.client_network),
                AttemptCounterKey::AllNetworksWithoutSignedInBrowsers(user_id),
            ],
        }
    }

    pub(crate) fn record_sign_in_attempt(
        &self,
        user_id: UserId,
    ) -> WebResult<RecordedPasswordAttempt> {
        self.counts
            .check_wait_and_record_password_attempt(&self.counters(user_id), Instant::now)
            .map_err(|retry_after| WebError::SignInBusy { retry_after })
    }

    pub(crate) fn remove_wrong_sign_in_attempts_through_recorded_attempt(
        &self,
        recorded_attempt: RecordedPasswordAttempt,
    ) {
        self.counts
            .remove_wrong_sign_in_attempts_through_recorded_attempt(recorded_attempt);
    }

    pub(crate) fn sign_in_cookie(&self, state: &ServerState, user_id: UserId) -> WebResult<String> {
        let claims = SignInCookieClaims {
            user_id,
            browser_id: self
                .browser_id_from_earlier_sign_in(user_id)
                .unwrap_or_else(Uuid::now_v7),
            exp: (chrono::Utc::now() + SIGN_IN_COOKIE_LIFETIME).timestamp(),
        };
        let token = sign_claims(&state.jwt_secret, &claims).context("sign the sign-in cookie")?;
        let secure = if state.config.server.use_tls {
            "; Secure"
        } else {
            ""
        };
        Ok(format!(
            "{SIGN_IN_COOKIE_NAME}={token}; HttpOnly{secure}; SameSite=Strict; Path=/; Max-Age={}",
            SIGN_IN_COOKIE_LIFETIME.num_seconds()
        ))
    }
}

#[cfg(test)]
mod tests;
