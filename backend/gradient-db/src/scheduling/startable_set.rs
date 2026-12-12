/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use gradient_entity::build::BuildStatus;
use gradient_types::DerivationId;
use gradient_types::events::EventBus;
use gradient_types::events::graph::StartableSetChanged;

use crate::status::TransitionChange;

type Waker = Box<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartableMoves {
    pub entered: HashSet<DerivationId>,
    pub left: HashSet<DerivationId>,
}

impl StartableMoves {
    fn enter(&mut self, derivation: DerivationId) {
        self.left.remove(&derivation);
        self.entered.insert(derivation);
    }

    fn leave(&mut self, derivation: DerivationId) {
        self.entered.remove(&derivation);
        self.left.insert(derivation);
    }

    fn record(&mut self, change: &TransitionChange) {
        match (change.from, change.to) {
            (BuildStatus::Queued, BuildStatus::Queued) => {}
            (_, BuildStatus::Queued) => self.enter(change.derivation),
            (BuildStatus::Queued, _) => self.leave(change.derivation),
            _ => {}
        }
    }

    fn absorb(&mut self, later: StartableMoves) {
        later.left.into_iter().for_each(|d| self.leave(d));
        later.entered.into_iter().for_each(|d| self.enter(d));
    }

    pub fn is_empty(&self) -> bool {
        self.entered.is_empty() && self.left.is_empty()
    }
}

/// Moves inside a transaction are staged until [`Self::publish`] after the commit.
/// The dispatcher is reading on its own connection and would see a promotion not yet `Queued`.
#[derive(Clone, Default)]
pub struct StartableSet {
    published: Arc<Mutex<StartableMoves>>,
    staged: Option<Arc<Mutex<StartableMoves>>>,
    waker: Arc<OnceLock<Waker>>,
    move_event_bus: Arc<OnceLock<EventBus>>,
}

impl std::fmt::Debug for StartableSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartableSet")
            .field("staged", &self.staged.is_some())
            .finish_non_exhaustive()
    }
}

impl StartableSet {
    pub fn on_move(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.waker.set(Box::new(waker));
    }

    pub fn set_move_event_bus(&self, bus: EventBus) {
        let _ = self.move_event_bus.set(bus);
    }

    pub fn record_received_moves(&self, moves: StartableMoves) {
        if moves.is_empty() {
            return;
        }
        lock(&self.published).absorb(moves);
        self.wake();
    }

    pub fn record(&self, changes: &[TransitionChange]) {
        self.update(|moves| changes.iter().for_each(|c| moves.record(c)));
    }

    pub fn enter(&self, derivations: impl IntoIterator<Item = DerivationId>) {
        self.update(|moves| derivations.into_iter().for_each(|d| moves.enter(d)));
    }

    pub fn take(&self) -> StartableMoves {
        std::mem::take(&mut *lock(&self.published))
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged: None,
            ..self.clone()
        }
    }

    pub fn staged_moves(&self) -> StartableMoves {
        self.staged
            .as_ref()
            .map(|staged| lock(staged).clone())
            .unwrap_or_default()
    }

    pub fn restore_staged_moves(&self, moves: StartableMoves) {
        if let Some(staged) = &self.staged {
            *lock(staged) = moves;
        }
    }

    pub fn publish(&self) {
        let Some(staged) = &self.staged else {
            return;
        };

        let moves = std::mem::take(&mut *lock(staged));
        self.commit(moves);
    }

    fn update(&self, f: impl FnOnce(&mut StartableMoves)) {
        match &self.staged {
            Some(staged) => f(&mut lock(staged)),
            None => {
                let mut moves = StartableMoves::default();
                f(&mut moves);
                self.commit(moves);
            }
        }
    }

    fn commit(&self, moves: StartableMoves) {
        if moves.is_empty() {
            return;
        }
        if let Some(bus) = self.move_event_bus.get() {
            bus.publish(StartableSetChanged {
                entered: moves.entered.iter().copied().collect(),
                left: moves.left.iter().copied().collect(),
            });
        }
        lock(&self.published).absorb(moves);
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }
}

fn lock(moves: &Mutex<StartableMoves>) -> std::sync::MutexGuard<'_, StartableMoves> {
    moves
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn change(derivation: DerivationId, from: BuildStatus, to: BuildStatus) -> TransitionChange {
        TransitionChange {
            derivation,
            from,
            to,
        }
    }

    fn woken(set: &StartableSet) -> Arc<AtomicUsize> {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        set.on_move(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        wakes
    }

    #[test]
    fn only_moves_across_queued_count() {
        let set = StartableSet::default();
        let (promoted, assigned, unrelated) = (
            DerivationId::now_v7(),
            DerivationId::now_v7(),
            DerivationId::now_v7(),
        );

        set.record(&[
            change(promoted, BuildStatus::Created, BuildStatus::Queued),
            change(assigned, BuildStatus::Queued, BuildStatus::Building),
            change(unrelated, BuildStatus::Building, BuildStatus::Completed),
            TransitionChange::unchanged(unrelated, BuildStatus::Queued),
        ]);

        let moves = set.take();
        assert_eq!(moves.entered, HashSet::from([promoted]));
        assert_eq!(moves.left, HashSet::from([assigned]));
        assert!(set.take().is_empty(), "taking drains the moves");
    }

    #[test]
    fn the_latest_move_of_a_derivation_wins() {
        let set = StartableSet::default();
        let d = DerivationId::now_v7();

        set.record(&[
            change(d, BuildStatus::Created, BuildStatus::Queued),
            change(d, BuildStatus::Queued, BuildStatus::Created),
        ]);
        assert_eq!(set.take().left, HashSet::from([d]));

        set.record(&[change(d, BuildStatus::Queued, BuildStatus::Created)]);
        set.enter([d]);
        let moves = set.take();
        assert_eq!(moves.entered, HashSet::from([d]));
        assert!(moves.left.is_empty());
    }

    #[test]
    fn a_transactions_moves_wait_for_its_commit() {
        let set = StartableSet::default();
        let wakes = woken(&set);
        let d = DerivationId::now_v7();

        let tx = set.staged();
        tx.staged()
            .record(&[change(d, BuildStatus::Created, BuildStatus::Queued)]);
        assert!(set.take().is_empty());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);

        tx.publish();
        assert_eq!(set.take().entered, HashSet::from([d]));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        let rolled_back = set.staged();
        rolled_back.record(&[change(d, BuildStatus::Created, BuildStatus::Queued)]);
        drop(rolled_back);
        assert!(set.take().is_empty());
    }

    #[test]
    fn only_committed_local_moves_reach_the_other_instances() {
        let set = StartableSet::default();
        let bus = EventBus::default();
        let mut events = bus.subscribe();
        set.set_move_event_bus(bus);
        let (committed, rolled_back, received) = (
            DerivationId::now_v7(),
            DerivationId::now_v7(),
            DerivationId::now_v7(),
        );

        let tx = set.staged();
        tx.record(&[change(committed, BuildStatus::Created, BuildStatus::Queued)]);
        tx.publish();
        set.staged().record(&[change(
            rolled_back,
            BuildStatus::Created,
            BuildStatus::Queued,
        )]);
        set.record_received_moves(StartableMoves {
            entered: HashSet::from([received]),
            left: HashSet::new(),
        });

        let announced: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event.clone())
            .collect();
        assert_eq!(
            announced,
            [gradient_types::Event::GraphStartableSetChanged(
                StartableSetChanged {
                    entered: vec![committed],
                    left: Vec::new(),
                }
            )]
        );
        assert_eq!(set.take().entered, HashSet::from([committed, received]));
    }

    #[test]
    fn a_move_outside_a_transaction_wakes_the_assigner_at_once() {
        let set = StartableSet::default();
        let wakes = woken(&set);
        let d = DerivationId::now_v7();

        set.staged()
            .unstaged()
            .record(&[change(d, BuildStatus::Created, BuildStatus::Queued)]);

        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(set.take().entered, HashSet::from([d]));
    }
}
