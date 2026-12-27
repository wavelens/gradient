/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::VecDeque;

use tokio::sync::mpsc::error::{SendError, TryRecvError};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const URGENT_ITEMS_BEFORE_OLDEST: usize = 3;

struct Queued<K, T> {
    key: K,
    item: T,
    urgent: bool,
}

pub struct KeyedUrgentSender<K, T>(UnboundedSender<Queued<K, T>>);

impl<K, T> Clone for KeyedUrgentSender<K, T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K, T> KeyedUrgentSender<K, T> {
    pub fn send(&self, key: K, item: T) -> Result<(), SendError<T>> {
        self.queue(key, item, false)
    }

    pub fn send_before_other_keys(&self, key: K, item: T) -> Result<(), SendError<T>> {
        self.queue(key, item, true)
    }

    fn queue(&self, key: K, item: T, urgent: bool) -> Result<(), SendError<T>> {
        self.0
            .send(Queued { key, item, urgent })
            .map_err(|SendError(queued)| SendError(queued.item))
    }
}

pub struct Receiver<K, T> {
    incoming: UnboundedReceiver<Queued<K, T>>,
    waiting: VecDeque<Queued<K, T>>,
    urgent_waiting: usize,
    taken_ahead_count: usize,
}

impl<K: PartialEq, T> Receiver<K, T> {
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            match self.try_recv() {
                Ok(item) => return Some(item),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => {}
            }
            let queued = self.incoming.recv().await?;
            self.keep(queued);
        }
    }

    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let nothing_incoming = loop {
            match self.incoming.try_recv() {
                Ok(queued) => self.keep(queued),
                Err(e) => break e,
            }
        };
        self.take_next().ok_or(nothing_incoming)
    }

    fn keep(&mut self, queued: Queued<K, T>) {
        self.urgent_waiting += usize::from(queued.urgent);
        self.waiting.push_back(queued);
    }

    fn take_next(&mut self) -> Option<T> {
        let position =
            if self.urgent_waiting == 0 || self.taken_ahead_count == URGENT_ITEMS_BEFORE_OLDEST {
                0
            } else {
                let urgent = self.waiting.iter().find(|queued| queued.urgent)?;
                self.waiting
                    .iter()
                    .position(|queued| queued.key == urgent.key)?
            };
        let next = self.waiting.remove(position)?;
        self.urgent_waiting -= usize::from(next.urgent);
        self.taken_ahead_count = match position {
            0 => 0,
            _ => self.taken_ahead_count + usize::from(next.urgent),
        };
        Some(next.item)
    }
}

/// The channel is unbounded. The sender can choose how many items to add. Urgent items arrive ahead of items for all other keys. The oldest waiting item is next after three urgent items in a row. Items with the same key always arrive in the order they were sent.
pub fn urgent_keyed_channel<K, T>() -> (KeyedUrgentSender<K, T>, Receiver<K, T>) {
    let (tx, incoming) = mpsc::unbounded_channel();
    let receiver = Receiver {
        incoming,
        waiting: VecDeque::new(),
        urgent_waiting: 0,
        taken_ahead_count: 0,
    };
    (KeyedUrgentSender(tx), receiver)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn received(rx: &mut Receiver<&str, u32>) -> Vec<u32> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn items_without_urgency_keep_the_order_in_which_they_were_sent() {
        let (tx, mut rx) = urgent_keyed_channel();
        for (key, item) in [("a", 1), ("b", 2), ("a", 3)] {
            tx.send(key, item).unwrap();
        }

        assert_eq!(received(&mut rx), [1, 2, 3]);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn an_urgent_item_brings_the_earlier_items_of_its_key_and_overtakes_the_rest() {
        let (tx, mut rx) = urgent_keyed_channel();
        for (key, item) in [("a", 1), ("b", 2), ("a", 3), ("b", 4)] {
            tx.send(key, item).unwrap();
        }
        tx.send_before_other_keys("b", 5).unwrap();
        tx.send("b", 6).unwrap();
        tx.send_before_other_keys("c", 7).unwrap();

        assert_eq!(received(&mut rx), [2, 4, 5, 7, 1, 3, 6]);
    }

    #[test]
    fn urgent_items_that_never_run_out_leave_a_share_for_the_oldest_items() {
        let (tx, mut rx) = urgent_keyed_channel();
        for (key, item) in [("a", 1), ("b", 2), ("a", 3)] {
            tx.send(key, item).unwrap();
        }

        let received: Vec<u32> = (0..12)
            .map(|_| {
                tx.send_before_other_keys("urgent", 0).unwrap();
                rx.try_recv().unwrap()
            })
            .collect();

        assert_eq!(received, [0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3]);
    }

    #[tokio::test]
    async fn waiting_items_are_received_after_the_sender_is_gone() {
        let (tx, mut rx) = urgent_keyed_channel();
        tx.send("a", 1).unwrap();
        tx.send("b", 2).unwrap();
        drop(tx);

        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn a_send_without_a_receiver_returns_the_item() {
        let (tx, rx) = urgent_keyed_channel();
        drop(rx);

        assert_eq!(tx.send("a", 1), Err(SendError(1)));
    }
}
