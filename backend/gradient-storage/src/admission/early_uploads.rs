/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use gradient_util::sync::Mutex;

use super::core::SessionId;

const MAX_EARLY_UPLOADS: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Total {
    uploads: usize,
    bytes: u64,
}

impl Total {
    fn plus(self, other: Self) -> Self {
        Self {
            uploads: self.uploads.saturating_add(other.uploads),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    fn minus(self, other: Self) -> Self {
        Self {
            uploads: self.uploads.saturating_sub(other.uploads),
            bytes: self.bytes.saturating_sub(other.bytes),
        }
    }

    fn fits_into(self, other: Self) -> bool {
        self.uploads <= other.uploads && self.bytes <= other.bytes
    }
}

#[derive(Default)]
struct Reserved {
    all: Total,
    by_session: HashMap<SessionId, Total>,
}

/// Count the uploads that the server stored before the build inputs get committed. These uploads
/// don't have a database record yet. A worker session can only reserve the capacity that the other
/// workers leave free, so one worker can get at most half of the limit.
pub(super) struct UnrecordedUploadTotals {
    limit: Total,
    reserved: Mutex<Reserved>,
}

impl UnrecordedUploadTotals {
    pub(super) fn new(bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            limit: Total {
                uploads: MAX_EARLY_UPLOADS,
                bytes,
            },
            reserved: Mutex::default(),
        })
    }

    pub(super) fn reserve_early_upload(
        self: &Arc<Self>,
        session: SessionId,
        uploads: usize,
        bytes: u64,
    ) -> Option<UploadReservation> {
        let size = Total { uploads, bytes };
        let mut reserved = self.reserved.lock();
        let of_session = reserved.by_session.get(&session).copied();
        let of_session = of_session.unwrap_or_default().plus(size);
        if !of_session.fits_into(self.limit.minus(reserved.all)) {
            return None;
        }
        reserved.all = reserved.all.plus(size);
        reserved.by_session.insert(session, of_session);
        Some(UploadReservation {
            totals: Arc::clone(self),
            session,
            size,
        })
    }
}

pub struct UploadReservation {
    totals: Arc<UnrecordedUploadTotals>,
    session: SessionId,
    size: Total,
}

impl Drop for UploadReservation {
    fn drop(&mut self) {
        let mut reserved = self.totals.reserved.lock();
        reserved.all = reserved.all.minus(self.size);
        let of_session = reserved.by_session.get(&self.session).copied();
        let rest = of_session.unwrap_or_default().minus(self.size);
        if rest == Total::default() {
            reserved.by_session.remove(&self.session);
        } else {
            reserved.by_session.insert(self.session, rest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_gets_no_more_than_what_it_leaves_for_the_others() {
        let totals = UnrecordedUploadTotals::new(100);
        let first = totals.reserve_early_upload(1, 1, 50).unwrap();
        assert!(totals.reserve_early_upload(1, 1, 1).is_none());
        let second = totals.reserve_early_upload(2, 1, 25).unwrap();
        assert!(totals.reserve_early_upload(2, 1, 1).is_none());
        assert!(totals.reserve_early_upload(3, 1, 12).is_some());

        drop(first);
        assert!(totals.reserve_early_upload(2, 1, 25).is_some());
        drop(second);
        assert_eq!(totals.reserved.lock().all, Total::default());
        assert!(totals.reserved.lock().by_session.is_empty());
    }

    #[test]
    fn the_number_of_uploads_is_limited_too() {
        let totals = UnrecordedUploadTotals::new(u64::MAX);
        let half = totals.reserve_early_upload(1, MAX_EARLY_UPLOADS / 2, 1);
        assert!(half.is_some());
        assert!(totals.reserve_early_upload(1, 1, 1).is_none());
        assert!(totals.reserve_early_upload(2, 1, 1).is_some());
    }
}
