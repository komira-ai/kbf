//! The in-memory index against the eviction conformance clauses (the clauses
//! `tests/postgres_evict.rs` runs against Postgres), and the answers of an index that keeps only
//! packs.

use std::time::Duration;

use kbf_pack_index::PackIndexError;
use kbf_pack_index::evict_conformance::run_all;
use kbf_pack_index::memory::MemoryPackBackend;

/// Asserts that the in-memory index passes every clause of the suite: what is held, the order
/// of the coldest by last use, the boundary of `unused_for`, a lookup and a repeated record as
/// a use written at most once a quantum, a touch that is no use, an eviction that forgets the
/// rows and the cells at once, a key being evicted that is not recorded, the oldest-first
/// evicting list, the batch bounds, tree lists, and the tree lists held of no use.
#[test]
fn the_memory_index_passes_every_evict_clause() {
    run_all(&MemoryPackBackend);
}

/// An index that keeps only packs, as one reached through a service that takes no eviction
/// calls: it implements the required calls and leaves the eviction calls to their defaults.
struct PacksOnly;

impl kbf_pack_index::PackIndex for PacksOnly {
    fn record_pack(
        &self,
        _: &kbf_pack_index::NewPack,
    ) -> Result<kbf_pack_index::Recorded, PackIndexError> {
        Err(PackIndexError::Unsupported)
    }

    fn pack(&self, _: &str) -> Result<Option<kbf_pack_index::PackInfo>, PackIndexError> {
        Ok(None)
    }

    fn locate(
        &self,
        digests: &[kbf_pack_index::BlobDigest],
    ) -> Result<Vec<Option<kbf_pack_index::Location>>, PackIndexError> {
        Ok(vec![None; digests.len()])
    }

    fn find_missing(
        &self,
        digests: &[kbf_pack_index::BlobDigest],
    ) -> Result<Vec<kbf_pack_index::BlobDigest>, PackIndexError> {
        Ok(digests.to_vec())
    }

    fn touch(&self, _: &[kbf_pack_index::BlobDigest]) -> Result<usize, PackIndexError> {
        Ok(0)
    }

    fn dead_packs(
        &self,
        _: Duration,
        _: usize,
    ) -> Result<Vec<kbf_pack_index::PackInfo>, PackIndexError> {
        Ok(Vec::new())
    }

    fn unreferenced_keys(&self, keys: &[String]) -> Result<Vec<String>, PackIndexError> {
        Ok(keys.to_vec())
    }
}

/// Asserts that an index that keeps only packs answers each of the eviction calls
/// `Unsupported`, so a frontend that reaches such an index evicts nothing and says why.
#[test]
fn an_index_without_eviction_answers_unsupported() {
    use kbf_pack_index::PackIndex as _;
    let unsupported = PackIndexError::Unsupported;
    assert_eq!(PacksOnly.held(), Err(unsupported.clone()));
    assert_eq!(
        PacksOnly.coldest(Duration::ZERO, true, 1),
        Err(unsupported.clone())
    );
    assert_eq!(
        PacksOnly.evict_pack("k", Duration::ZERO),
        Err(unsupported.clone())
    );
    assert_eq!(PacksOnly.evicting(1), Err(unsupported.clone()));
    assert_eq!(PacksOnly.evicted("k"), Err(unsupported.clone()));
    assert_eq!(PacksOnly.hold_trees(&[]), Err(unsupported));
}
