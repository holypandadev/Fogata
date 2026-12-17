//! Fogata addition: inbound streams of one protocol wait in two queues, one for peers the
//! application knows and one for everyone else, so streams from strangers never take the
//! places of those from members (see FOGATA.md, change 2).

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures::{StreamExt as _, channel::mpsc};

/// The senders of the two queues of one protocol.
pub(crate) struct Senders<T> {
    known: mpsc::Sender<T>,
    others: mpsc::Sender<T>,
}

/// The receiving end of both queues: takes from each in turn, so neither waits behind a
/// full other one.
pub(crate) struct Receivers<T> {
    known: mpsc::Receiver<T>,
    others: mpsc::Receiver<T>,
    /// Whether the queue of the others is looked at first next time.
    others_first: bool,
}

/// Two queues that keep up to `each` items apiece.
pub(crate) fn lanes<T>(each: usize) -> (Senders<T>, Receivers<T>) {
    let (known, known_rx) = mpsc::channel(each);
    let (others, others_rx) = mpsc::channel(each);
    (
        Senders { known, others },
        Receivers {
            known: known_rx,
            others: others_rx,
            others_first: false,
        },
    )
}

impl<T> Senders<T> {
    /// Queues `item` in the queue of known peers when `known`, else in the others'.
    pub(crate) fn try_send(&mut self, known: bool, item: T) -> Result<(), mpsc::TrySendError<T>> {
        if known {
            self.known.try_send(item)
        } else {
            self.others.try_send(item)
        }
    }

    /// Whether the receiving end is gone.
    pub(crate) fn is_closed(&self) -> bool {
        self.known.is_closed() || self.others.is_closed()
    }
}

impl<T> futures::Stream for Receivers<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut ended = 0;
        for others in [self.others_first, !self.others_first] {
            let queue = if others {
                &mut self.others
            } else {
                &mut self.known
            };
            match queue.poll_next_unpin(cx) {
                Poll::Ready(Some(item)) => {
                    self.others_first = !others;
                    return Poll::Ready(Some(item));
                }
                Poll::Ready(None) => ended += 1,
                Poll::Pending => {}
            }
        }
        if ended == 2 {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use super::*;

    fn next<T>(receivers: &mut Receivers<T>) -> Option<T> {
        match receivers.poll_next_unpin(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(item) => item,
            Poll::Pending => None,
        }
    }

    /// A queue full of others' items leaves the known peers' room as it was.
    #[test]
    fn others_never_take_the_places_of_known_peers() {
        let (mut senders, mut receivers) = lanes::<u32>(4);
        let mut others = 0;
        while senders.try_send(false, others).is_ok() {
            others += 1;
        }
        assert!(others < 10, "the others' queue has no end");
        for item in 100..100 + others {
            senders
                .try_send(true, item)
                .expect("a known peer's item found no room");
        }
        assert!(senders.try_send(true, 999).unwrap_err().is_full());
        // Taken in turn, one of each, so neither waits behind the other.
        let taken: Vec<u32> = std::iter::from_fn(|| next(&mut receivers)).collect();
        let (known, other): (Vec<u32>, Vec<u32>) = taken.iter().partition(|i| **i >= 100);
        assert_eq!(known, (100..100 + others).collect::<Vec<_>>());
        assert_eq!(other, (0..others).collect::<Vec<_>>());
        for pair in taken.chunks(2) {
            assert_eq!(pair.iter().filter(|i| **i >= 100).count(), 1, "{taken:?}");
        }
    }

    /// With one queue empty, the other is taken from without waiting for it.
    #[test]
    fn one_empty_queue_holds_up_nothing() {
        let (mut senders, mut receivers) = lanes::<u32>(4);
        for item in 0..3 {
            senders.try_send(false, item).unwrap();
        }
        assert_eq!(next(&mut receivers), Some(0));
        assert_eq!(next(&mut receivers), Some(1));
        senders.try_send(true, 100).unwrap();
        assert_eq!(next(&mut receivers), Some(100));
        assert_eq!(next(&mut receivers), Some(2));
        assert_eq!(next(&mut receivers), None);
    }

    /// The receiving end ends once both queues' senders are gone, and the senders see it
    /// gone once it is dropped.
    #[test]
    fn the_queues_end_together() {
        let (mut senders, mut receivers) = lanes::<u32>(4);
        senders.try_send(true, 1).unwrap();
        drop(senders);
        assert_eq!(next(&mut receivers), Some(1));
        assert!(matches!(
            receivers.poll_next_unpin(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(None)
        ));
        let (senders, receivers) = lanes::<u32>(4);
        assert!(!senders.is_closed());
        drop(receivers);
        assert!(senders.is_closed());
    }
}
