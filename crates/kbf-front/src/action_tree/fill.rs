//! The fill: a tree list left with no L2 sidecar gets one soon after its write.
//!
//! Dual emission ([`Sidecars::emit`]) writes a list's sidecar from recorded cells, and the cells
//! a whole object of at most one cell (1 MiB) has by its key, and reads no object. A list naming
//! another object whose cells no writer recorded (a job's output, a whole object over 1 MiB
//! that a client uploaded or a tree found in the store, the base tree's objects before they
//! were recorded, a pack written before cells were recorded or adopted) is recorded unlisted
//! and, with fills ([`Sidecars::with_fills`]), queued here. The tree writer's dual emission
//! reads those objects at the list's write instead, as a fill does, and queues here only a list
//! whose sidecar that could not write (`Sidecars::emit_staged`). One
//! task per [`Sidecars`] (and its clones) runs the miss path's backfill ([`Sidecars::backfill`],
//! whose failure is counted here and not in `kbf_l2_sidecars_total`) on the queued lists, one at
//! a time in the order they were queued, with the cells of a whole object of one cell derived as
//! dual emission derives them: each other object a list names that has no cells is read once
//! and its cells recorded, the sidecar is written and the tree's unlisted row dropped. Since
//! cells are recorded by object, not by list, the next list naming the same objects gets its
//! sidecar at its write, and reads nothing.
//!
//! So what a fill reads is bounded by the objects, not the lists: an object is read by a fill
//! only while it has no recorded cells and is not a whole object of one cell, each such object
//! once for the list being filled (its size, in [`super::sidecar::READ_WINDOW`] pieces, a few
//! objects read at once and one piece of each in hand at a time), and never again once its cells
//! are recorded. A list's fill reads at most the
//! sum of the sizes of those of its objects; the queue holds at most its limit of list bytes.
//!
//! The queue holds the bytes of each list (a list is not read again from the store), each tree
//! once, at most the limit [`Sidecars::with_fills`] was given in all: a list that would take it
//! over is dropped and counted, and keeps its unlisted row for the operator's backfill
//! (`kbf-l2-backfill`). The task ends when the queue is empty and the next queued list starts
//! another. A fill that fails (an object the store lost, a store or index error) is counted and
//! logged; the list keeps its unlisted row. A fill that panics (a bug) ends its task and leaves
//! the queue not running and its tree no longer queued, so the next list queued starts a task
//! again, which takes the lists still waiting. Nothing here fails or delays a list's write.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tokio::sync::Notify;

use super::sidecar::{SidecarError, Sidecars, Single};

/// The bytes of tree lists a frontend's fill queue holds at most ([`Sidecars::with_fills`]).
pub const FILL_QUEUE_BYTES: u64 = 256 << 20;

/// The lists queued for a fill, and whether a task is running them.
pub(crate) struct Fills {
    limit: u64,
    state: Mutex<Queue>,
    /// Told when the task ends: the queue empty, or a fill that panicked or was cancelled.
    idle: Notify,
}

#[derive(Default)]
struct Queue {
    /// The lists waiting, oldest first: the tree id and the list's bytes.
    waiting: VecDeque<([u8; 32], Bytes)>,
    /// The trees waiting or being filled.
    queued: BTreeSet<[u8; 32]>,
    /// The bytes of the lists waiting or being filled.
    bytes: u64,
    /// A task is running the queue.
    running: bool,
}

impl Fills {
    /// A queue of lists holding at most `limit` bytes.
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            state: Mutex::default(),
            idle: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The fill [`Sidecars::run_fills`] has in hand: the tree and its list's length, while its
/// fill runs. Dropped with a fill in hand (the fill panicked, or the task was cancelled), it
/// leaves the queue as the task would have: the tree no longer queued nor its bytes held, the
/// queue not running, and whoever waits on [`Sidecars::settled`] told. The next list queued
/// starts a task again, which takes the lists still waiting.
struct InHand<'a> {
    fills: &'a Fills,
    filling: Option<([u8; 32], u64)>,
}

impl Drop for InHand<'_> {
    fn drop(&mut self) {
        let Some((tree, len)) = self.filling.take() else {
            return;
        };
        {
            let mut queue = self.fills.lock();
            queue.queued.remove(&tree);
            queue.bytes -= len;
            queue.running = false;
        }
        self.fills.idle.notify_waiters();
    }
}

impl Sidecars {
    /// Queues the list `v2` of the tree `tree` for a fill, if these sidecars fill, and starts
    /// the task that runs the queue if none is running. A tree already queued is not queued
    /// again; a list that would take the queue over its limit is dropped and counted.
    pub(super) fn queue_fill(&self, tree: [u8; 32], v2: &[u8]) {
        let Some(fills) = &self.fills else {
            return;
        };
        let len = v2.len() as u64;
        let start = {
            let mut queue = fills.lock();
            if queue.queued.contains(&tree) {
                return;
            }
            if queue.bytes.saturating_add(len) > fills.limit {
                self.counters.fills.dropped.add(1);
                tracing::debug!("the fill queue is full: the tree list is left to the backfill");
                return;
            }
            queue.queued.insert(tree);
            queue.bytes += len;
            queue.waiting.push_back((tree, Bytes::copy_from_slice(v2)));
            !std::mem::replace(&mut queue.running, true)
        };
        if start {
            tokio::spawn(self.clone().run_fills(Arc::clone(fills)));
        }
    }

    /// Fills the queued lists one at a time until the queue is empty. A fill that panics (a bug)
    /// ends the task, and leaves the queue as an ended task does ([`InHand`]).
    async fn run_fills(self, fills: Arc<Fills>) {
        let mut in_hand = InHand {
            fills: &fills,
            filling: None,
        };
        loop {
            let next = {
                let mut queue = fills.lock();
                let next = queue.waiting.pop_front();
                if next.is_none() {
                    queue.running = false;
                }
                next
            };
            let Some((tree, v2)) = next else {
                fills.idle.notify_waiters();
                return;
            };
            let len = v2.len() as u64;
            in_hand.filling = Some((tree, len));
            self.fill(&v2).await;
            in_hand.filling = None;
            let mut queue = fills.lock();
            queue.queued.remove(&tree);
            queue.bytes -= len;
        }
    }

    /// One fill: the miss path's backfill of `v2`, counted by how it ended.
    async fn fill(&self, v2: &[u8]) {
        let fills = &self.counters.fills;
        match self.backfill_counted(v2, Single::Derive).await {
            Ok(done) => {
                fills.written.add(1);
                tracing::debug!(?done, "a tree list's L2 sidecar was filled");
            }
            Err(error) => {
                match error {
                    SidecarError::Lost { .. } => fills.lost.add(1),
                    _ => fills.failed.add(1),
                }
                tracing::warn!(%error, "a tree list's L2 sidecar was not filled: it is left to the backfill");
            }
        }
    }

    /// Waits until no task is running the queue: every list queued is filled, or a fill panicked
    /// (the lists still waiting then wait for the next list queued, which starts a task again).
    /// With no fills, at once.
    pub async fn settled(&self) {
        let Some(fills) = &self.fills else {
            return;
        };
        loop {
            let idle = fills.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !fills.lock().running {
                return;
            }
            idle.await;
        }
    }
}
