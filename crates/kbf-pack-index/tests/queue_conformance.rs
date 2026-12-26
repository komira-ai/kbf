//! The pack index behind the line its calls take turns in ([`Queued`]) against every
//! conformance suite of the index: the clauses P1 to P12, the action cache's, the cells', the
//! Directories' and eviction's, as `tests/pack_index_memory.rs` and its neighbours run them
//! against the in-memory index alone. The line has two connections, so the clauses that call
//! from several threads at once wait in it.

use std::num::NonZeroU32;
use std::sync::Arc;

use kbf_pack_index::conformance::PackBackend;
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_pack_index::queue::Queued;
use kbf_pack_index::share::{ServerLimits, Share};
use kbf_pack_index::{
    action_conformance, cells_conformance, conformance, directory_conformance, evict_conformance,
};
use kbf_state::ManualClock;

/// An in-memory index behind a line of two connections.
struct QueuedBackend;

fn share() -> Share {
    let server = ServerLimits {
        max_connections: 13,
        reserved: 3,
    };
    Share::of(server, NonZeroU32::MIN, 8).expect("two connections for the index")
}

impl PackBackend for QueuedBackend {
    type Index = Queued<MemoryPackIndex>;

    fn open_index(&self, clock: Arc<ManualClock>) -> Queued<MemoryPackIndex> {
        let line = Arc::new(ManualClock::default());
        Queued::new(MemoryPackIndex::new(clock), share(), line)
    }

    fn reconnect(&self, index: &Queued<MemoryPackIndex>) -> Queued<MemoryPackIndex> {
        let line = Arc::new(ManualClock::default());
        Queued::new(index.inner().handle(), share(), line)
    }
}

/// Asserts that the queued index passes every clause of the pack index's suite, as the index
/// behind it does.
#[test]
fn the_queued_index_passes_every_clause() {
    conformance::run_all(&QueuedBackend);
}

/// Asserts that the queued index passes every clause of the action cache's suite.
#[test]
fn the_queued_index_passes_every_action_clause() {
    action_conformance::run_all(&QueuedBackend);
}

/// Asserts that the queued index passes every clause of the cells' suite.
#[test]
fn the_queued_index_passes_every_cells_clause() {
    cells_conformance::run_all(&QueuedBackend);
}

/// Asserts that the queued index passes every clause of the Directories' suite.
#[test]
fn the_queued_index_passes_every_directory_clause() {
    directory_conformance::run_all(&QueuedBackend);
}

/// Asserts that the queued index passes every clause of eviction's suite.
#[test]
fn the_queued_index_passes_every_eviction_clause() {
    evict_conformance::run_all(&QueuedBackend);
}
