//! The scan of the bucket: every stored version 2 tree list `cas/l/<id>` that lacks its sidecar
//! `cas/l2/<id>`, found by listing both prefixes in key order and joining them by id.
//!
//! Lists written by earlier releases have no row in the pack index, so the backfill pass never
//! sees them. The scan holds one page of each prefix at a time. An id with a sidecar is
//! counted and passed. Of the others, the listing's size says which cannot be a list (under 64
//! bytes, or over what a reader takes); of the rest, the first 8 bytes are read and compared
//! with the magic of a version 2 list. A dry run counts what it finds; an apply reads the list
//! whole and hands it to the engine, as the backfill pass does.

use std::collections::VecDeque;
use std::sync::Arc;

use kbf_front::action_tree::{Sidecars, Sleeper};
use kbf_front::large_backfill::LargeStore;
use kbf_objstore::{ObjectKey, ObjectStoreError};
use kbf_pack_index::PackIndex;
use tierstore::{MAX_TREE_LIST_BYTES, is_tree_list_v2};

use crate::backfill::{Applied, apply_list};
use crate::cli::Mode;
use crate::error::Error;
use crate::pace::{Clock, Pace};
use crate::report::Scan;
use crate::store::{Listed, Lister, Stores};

/// The prefix of the tree lists.
pub(crate) const LISTS: &str = "cas/l/";

/// The prefix of the sidecars.
pub(crate) const SIDECARS: &str = "cas/l2/";

/// The header of a version 2 list: nothing shorter is one.
const MIN_LIST_BYTES: u64 = 64;

/// The bytes read of a candidate: the magic.
pub(crate) const PROBE_BYTES: u64 = 8;

/// What the scan needs besides the index and the stores.
pub struct Settings {
    /// What the run does.
    pub mode: Mode,
    /// Spaces the probes and the lists handled.
    pub pace: Pace,
    /// The most lists to handle.
    pub limit: Option<u64>,
    /// Resume after this id.
    pub start_after: Option<String>,
}

/// Whether `text` is a tree id: 64 lowercase hex digits.
#[must_use]
pub fn is_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The keys under one prefix, a page at a time.
pub(crate) struct Keys<'a> {
    lister: &'a dyn Lister,
    prefix: &'static str,
    after: Option<String>,
    page: VecDeque<Listed>,
    done: bool,
}

impl<'a> Keys<'a> {
    pub(crate) fn new(lister: &'a dyn Lister, prefix: &'static str, after: Option<String>) -> Self {
        Self {
            lister,
            prefix,
            after,
            page: VecDeque::new(),
            done: false,
        }
    }

    /// The next key, left in place; `None` at the end of the prefix.
    pub(crate) async fn peek(&mut self) -> Result<Option<Listed>, Error> {
        while self.page.is_empty() && !self.done {
            self.fill().await?;
        }
        Ok(self.page.front().cloned())
    }

    /// Drops the key `peek` returned.
    pub(crate) fn pop(&mut self) {
        self.page.pop_front();
    }

    async fn fill(&mut self) -> Result<(), Error> {
        let prefix = self.prefix;
        let listed = self.lister.page(prefix, self.after.as_deref()).await;
        let page = listed.map_err(|error| Error::failed(format!("listing {prefix}: {error}")))?;
        let Some(last) = page.objects.last() else {
            self.done = true;
            return Ok(());
        };
        self.after = Some(last.key.as_str().to_owned());
        self.done = !page.more;
        self.page.extend(page.objects);
        Ok(())
    }
}

/// What the first bytes of an object said.
enum Probed {
    List,
    NotAList,
    Gone,
    Failed(String),
}

/// The scan. `report` is filled as it goes, so a failure leaves the counts of the lists done.
///
/// # Errors
/// [`Error::Failed`] when a page of either prefix cannot be listed.
pub async fn run(
    settings: Settings,
    index: &Arc<dyn PackIndex>,
    stores: &Stores,
    clock: &dyn Clock,
    sleeper: &dyn Sleeper,
    report: &mut Scan,
) -> Result<(), Error> {
    let Settings {
        mode,
        mut pace,
        limit,
        start_after,
    } = settings;
    let sidecars = Sidecars::new(Arc::clone(index), Arc::clone(&stores.store));
    let resume = |prefix: &str| start_after.as_ref().map(|id| format!("{prefix}{id}"));
    let mut lists = Keys::new(stores.lister.as_ref(), LISTS, resume(LISTS));
    let mut sides = Keys::new(stores.lister.as_ref(), SIDECARS, resume(SIDECARS));
    loop {
        let Some(entry) = lists.peek().await? else {
            report.finished = true;
            return Ok(());
        };
        lists.pop();
        report.keys_listed += 1;
        let tail = entry.key.as_str().strip_prefix(LISTS).unwrap_or_default();
        if !is_id(tail) {
            report.keys_not_ids += 1;
            continue;
        }
        let id = tail.to_owned();
        let has_sidecar = sidecar_of(&mut sides, &id).await?;
        report.last_key = Some(id.clone());
        if has_sidecar {
            report.with_sidecar += 1;
        } else if entry.size < MIN_LIST_BYTES {
            report.too_small += 1;
        } else if entry.size > MAX_TREE_LIST_BYTES as u64 {
            report.too_large += 1;
        } else {
            let at = Candidate {
                mode,
                id: &id,
                key: &entry.key,
                len: entry.size,
            };
            let others = Others {
                store: &stores.store,
                sidecars: &sidecars,
                clock,
                sleeper,
            };
            candidate(&at, &others, &mut pace, report).await;
            if limit.is_some_and(|limit| report.lists_seen >= limit) {
                return Ok(());
            }
        }
    }
}

/// Whether the sidecar of `id` is listed: the sidecars before it are passed.
pub(crate) async fn sidecar_of(sides: &mut Keys<'_>, id: &str) -> Result<bool, Error> {
    while let Some(side) = sides.peek().await? {
        let tail = side.key.as_str().strip_prefix(SIDECARS).unwrap_or_default();
        match tail.cmp(id) {
            std::cmp::Ordering::Less => sides.pop(),
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Greater => return Ok(false),
        }
    }
    Ok(false)
}

/// The list the scan is at.
struct Candidate<'a> {
    mode: Mode,
    id: &'a str,
    key: &'a ObjectKey,
    len: u64,
}

/// What handling a candidate calls on.
struct Others<'a> {
    store: &'a Arc<dyn LargeStore>,
    sidecars: &'a Sidecars,
    clock: &'a dyn Clock,
    sleeper: &'a dyn Sleeper,
}

/// A list of no sidecar that might be one: its first bytes are read, and a list is counted or
/// (in an apply) written.
async fn candidate(at: &Candidate<'_>, with: &Others<'_>, pace: &mut Pace, report: &mut Scan) {
    pace.wait(with.clock, with.sleeper).await;
    report.probed += 1;
    match probe(with.store, at.key).await {
        Probed::List => {}
        Probed::NotAList => {
            report.not_a_list += 1;
            return;
        }
        Probed::Gone => {
            report.gone += 1;
            return;
        }
        Probed::Failed(detail) => {
            report.failed += 1;
            report.problem(at.id, "failed", detail);
            return;
        }
    }
    report.lists_seen += 1;
    if at.mode == Mode::DryRun {
        report.would_write += 1;
        return;
    }
    pace.wait(with.clock, with.sleeper).await;
    match apply_list(with.store, with.sidecars, at.id, at.key, at.len).await {
        Applied::Written { objects, bytes } => {
            report.written += 1;
            report.objects_read += objects;
            report.bytes_read += bytes;
        }
        Applied::NotFound => report.gone += 1,
        Applied::Lost(detail) => {
            report.lost += 1;
            report.problem(at.id, "lost", detail);
        }
        Applied::NotAList(_) => report.not_a_list += 1,
        Applied::Failed(detail) => {
            report.failed += 1;
            report.problem(at.id, "failed", detail);
        }
    }
}

/// Reads the first 8 bytes of `key` and compares them with the magic of a version 2 list.
async fn probe(store: &Arc<dyn LargeStore>, key: &ObjectKey) -> Probed {
    match store.read_range(key, 0, PROBE_BYTES).await {
        Ok(bytes) if is_tree_list_v2(&bytes) => Probed::List,
        Ok(_) => Probed::NotAList,
        Err(ObjectStoreError::NotFound(_)) => Probed::Gone,
        Err(error) => Probed::Failed(format!("reading the first bytes of {key}: {error}")),
    }
}
