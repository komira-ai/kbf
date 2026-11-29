//! [`publish`]: the frontend's start writes the kbf base tree of its release to the object store
//! (docs/design/actions-as-jobs.md, 3.3, "Published by the frontend").
//!
//! The release installs the frontend with its bundles, one per Linux platform
//! (`kbf-base-tree-<commit>-<platform>.tree.tar`, [`kbf_tree_bundle`]) and the release's
//! `SHA256SUMS` in one directory. [`publish`] takes the bundle of one platform and
//!
//! 1. **checks it against `SHA256SUMS`**: the sums file lists the bundle's name exactly once and
//!    the file's SHA-256 is the listed one. The file is hashed as a stream on a blocking
//!    thread, never held;
//! 2. **reads it** on a blocking thread, one object at a time, handing each over a channel of
//!    one place: an object being read, one waiting, the objects being written (up to
//!    [`IN_FLIGHT`]) and the root held back are all of it that is in memory, besides what step 5
//!    keeps. Every object is checked against its name as it is read. The facts must be of the
//!    asked commit and platform;
//! 3. **writes each object the store lacks** to `cas/l/<sha256>` ([`large_key`]), up to
//!    [`IN_FLIGHT`] objects at once, taken in the bundle's order, and the root manifest last,
//!    once every other object is in the store: the length of the key is asked first (an object
//!    of its length is held, nothing is sent; one of another length is refused, not replaced),
//!    and an absent key gets a create-only write, where an existing key
//!    ([`ObjectStoreError::AlreadyExists`]) is success, since the key is bound to its content.
//!    The length check and the write of an object are one call of the start to the store, made
//!    again as [`StartRetry`] says while the store answers that it is busy or restarting (a 503
//!    `SlowDown`, a 5xx, a refused connection), up to its bound: a retry asks the length again,
//!    so a write an earlier attempt did store is held. The first call that fails ends the
//!    publish; the calls in flight beside it are dropped, and the root is not written;
//! 4. **checks the root**: the object the facts name is read by [`BaseTree::new`] when the
//!    bundle reaches it, before it is written, so a root tierstore cannot read or that holds a
//!    name an action tree keeps ([`BaseTreeError::Reserved`]) is never written, and a bundle with
//!    no such object is refused. The tree is named by the root alone, so none of the objects
//!    written before it is reachable from anything;
//! 5. **lists the tree** when it is asked to (`list`, for the tree lists of jobs:
//!    `--executor-input-tree provider`, or a frontend with Macs; [`BaseTree::listed`]): every
//!    object that begins as a tree manifest does (`{"v":1,`) and is no longer than a manifest
//!    may be ([`MAX_MANIFEST_BYTES`]) is kept while the bundle is read, and the tree is
//!    flattened from them once the root is read; they are dropped then. A file whose bytes begin
//!    the same way is kept too, up to that length: the bundle does not say which objects are
//!    manifests. A tree that cannot be listed is refused before its root is written. Not asked,
//!    nothing is kept and the base tree is not listed.
//!
//! A second release on the same pin writes only its `kbf-task`, its `.kbf-tools` manifest and
//! its root: every other object costs one length check.
//!
//! Every refusal is a [`PublishError`] that names what failed. Nothing is deleted; objects
//! written before a refusal stay, which is harmless: they are content-named and nothing names
//! them.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::{self, FuturesUnordered};
use kbf_objstore::ObjectStoreError;
use kbf_tree_bundle::{BundleError, Facts, Item, ReadError, file_name};
use kbf_types::{Digest, DigestFunction};
use sha2::{Digest as _, Sha256};
use tierstore::MAX_MANIFEST_BYTES;
use tokio::sync::mpsc;

use crate::action_tree::{BaseFacts, BaseTree, BaseTreeError};
use crate::large_backfill::{LargeStore, large_key};
use crate::start_retry::{Ended, GaveUp, StartRetry, retriable};

/// The release's sums file, in the directory of its bundles: `sha256sum`'s lines.
pub const SUMS: &str = "SHA256SUMS";

/// The objects a reader hands the writer ahead of it: one waiting, so besides the objects being
/// written ([`IN_FLIGHT`]), the root held back and the manifests kept to list it, at most two
/// are in memory (read, waiting). The bound is a number of objects, not bytes: a base tree's
/// largest objects are a few megabytes, and the whole bundle tens of megabytes.
const CHANNEL: usize = 1;

/// How many objects' length checks and writes are made at once. A base tree is thousands of
/// objects; made one at a time, each a round trip to a store that may be busy, they held a
/// frontend's start (and so its health check) for tens of minutes.
const IN_FLIGHT: usize = 16;

/// How every tree manifest begins (tierstore's `tree_manifest`, version 1): the objects kept to
/// list the base tree from.
const MANIFEST_HEAD: &[u8] = br#"{"v":1,"#;

/// The bytes the bundle is hashed in at a time.
const READ: usize = 1 << 16;

/// What [`publish`] made.
#[derive(Clone, Debug)]
pub struct Published {
    /// The base tree: its root manifest's children, its facts, and every entry listed.
    pub base: BaseTree,
    /// The root manifest's digest: the base tree's name.
    pub root: Digest,
    /// What the bundle says.
    pub facts: Facts,
    /// The objects this call wrote.
    pub written: u64,
    /// The objects the store held already (or whose key was taken while this call wrote).
    pub held: u64,
}

/// Why the base tree was not published. Each names what failed.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// The build does not know its commit, so it has no bundle to name.
    #[error("this build does not know its commit, so it has no base tree")]
    NoCommit,
    /// The sums file is not there.
    #[error("{path}: the release's sums file is missing")]
    NoSums {
        /// Where it should be.
        path: PathBuf,
    },
    /// A line of the sums file is not `<sha256>  <file name>`.
    #[error("{path}: line {line} is not `<sha256 in lowercase hex>  <file name>` and a newline")]
    SumsLine {
        /// The sums file.
        path: PathBuf,
        /// Its number, from 1.
        line: usize,
    },
    /// The sums file does not list the bundle.
    #[error("{path} does not list {name}")]
    NotListed {
        /// The sums file.
        path: PathBuf,
        /// The bundle's name.
        name: String,
    },
    /// The sums file lists the bundle twice.
    #[error("{path} lists {name} more than once")]
    ListedTwice {
        /// The sums file.
        path: PathBuf,
        /// The bundle's name.
        name: String,
    },
    /// The bundle is not there.
    #[error("{path}: the release's bundle for this platform is missing")]
    NoBundle {
        /// Where it should be.
        path: PathBuf,
    },
    /// A file could not be read.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// What failed.
        #[source]
        source: io::Error,
    },
    /// The bundle's bytes are not the listed ones.
    #[error("{path}: its SHA-256 is {actual}, but {sums} lists {listed}")]
    Digest {
        /// The bundle.
        path: PathBuf,
        /// The sums file.
        sums: PathBuf,
        /// The digest the sums file lists.
        listed: String,
        /// The digest of the file.
        actual: String,
    },
    /// The bundle is not one.
    #[error("{path}: {source}")]
    Bundle {
        /// The bundle.
        path: PathBuf,
        /// What is wrong with it.
        #[source]
        source: BundleError,
    },
    /// The bundle gave no facts.
    #[error("{path}: the bundle gave no facts")]
    NoFacts {
        /// The bundle.
        path: PathBuf,
    },
    /// The facts are of another commit than the one asked.
    #[error("{path}: the bundle is of commit {got:?}, not {want:?}")]
    Commit {
        /// The bundle.
        path: PathBuf,
        /// The commit it says.
        got: String,
        /// The commit asked.
        want: String,
    },
    /// The facts are of another platform than the one asked.
    #[error("{path}: the bundle is of platform {got:?}, not {want:?}")]
    Platform {
        /// The bundle.
        path: PathBuf,
        /// The platform it says.
        got: String,
        /// The platform asked.
        want: String,
    },
    /// The store failed a call.
    #[error("{key}: the store failed the {call}: {source}")]
    Store {
        /// The key of the object.
        key: String,
        /// `length check` or `write`.
        call: &'static str,
        /// What the store said.
        #[source]
        source: ObjectStoreError,
    },
    /// The store kept failing a call, with answers that are retried, until the bound of the
    /// [`StartRetry`] passed.
    #[error("{0}")]
    GaveUp(Box<GaveUp<PublishError>>),
    /// An object of another length than its content is held at its key.
    #[error("{key}: the store holds {held} bytes where the object is {want}")]
    Length {
        /// The key of the object.
        key: String,
        /// The length held.
        held: u64,
        /// The object's length.
        want: u64,
    },
    /// The bundle holds no object the facts name as the root.
    #[error("{path}: the bundle holds no object {root}, the root its facts name")]
    NoRoot {
        /// The bundle.
        path: PathBuf,
        /// The root the facts name.
        root: String,
    },
    /// The root manifest is not a base tree.
    #[error("{path}: {source}")]
    Base {
        /// The bundle.
        path: PathBuf,
        /// What is wrong with the root.
        #[source]
        source: BaseTreeError,
    },
    /// A blocking task did not finish.
    #[error("a task of the publish stopped: {0}")]
    Task(String),
}

/// Publishes the kbf base tree of the release `commit` for `platform` (`linux-x86_64` or
/// `linux-arm64`) from the bundle in `dir`, into `store`, and lists it if `list` says so.
///
/// # Errors
/// A [`PublishError`], which names what failed: the commit is not known, the sums file or the
/// bundle is missing, the sums file does not list the bundle or lists other bytes, the bundle is
/// not one or is of another commit or platform, an object's length at its key is not its own,
/// the store failed (at once, or with answers `retry` retries until its bound:
/// [`PublishError::GaveUp`]), or the root is missing or not a base tree, or, with `list`, the
/// tree cannot be listed.
pub async fn publish(
    dir: &Path,
    commit: &str,
    platform: &str,
    store: Arc<dyn LargeStore>,
    list: bool,
    retry: &StartRetry,
) -> Result<Published, PublishError> {
    if commit.is_empty() {
        return Err(PublishError::NoCommit);
    }
    let name = file_name(commit, platform);
    let sums = dir.join(SUMS);
    let bundle = dir.join(&name);
    let listed = {
        let (sums, name) = (sums.clone(), name.clone());
        blocking(move || listed_digest(&sums, &name)).await?
    };
    let file = {
        let (bundle, sums) = (bundle.clone(), sums.clone());
        blocking(move || checked_file(&bundle, &sums, &listed)).await?
    };
    let (send, receive) = mpsc::channel(CHANNEL);
    let reading = {
        let bundle = bundle.clone();
        blocking(move || hand_over(file, &bundle, &send))
    };
    let writing = write_all(receive, (&*store, retry), &bundle, (commit, platform), list);
    let (read, written) = futures::future::join(reading, writing).await;
    // A bundle that is not one is the cause of whatever the writer then found missing.
    read?;
    written
}

/// The name of the bundle of `commit` for `platform` in a release's directory.
#[must_use]
pub fn bundle_name(commit: &str, platform: &str) -> String {
    file_name(commit, platform)
}

/// Whether `dir` holds what [`publish`] reads for `commit` and `platform`: a sums file that
/// lists the bundle once, and a file of the bundle's name. Nothing is hashed (a cheap look, for
/// a cache's hit; [`publish`] hashes the bundle before it reads it).
#[must_use]
pub fn is_staged(dir: &Path, commit: &str, platform: &str) -> bool {
    let name = file_name(commit, platform);
    listed_digest(&dir.join(SUMS), &name).is_ok() && dir.join(name).is_file()
}

/// Checks the bundle of `commit` for `platform` in `dir` against the sums file there: listed
/// once and hashing to the listed digest. Blocks while it hashes.
///
/// # Errors
/// A [`PublishError`]: the sums file or the bundle is missing, the sums file does not list the
/// bundle or lists other bytes.
pub fn verify(dir: &Path, commit: &str, platform: &str) -> Result<(), PublishError> {
    let name = file_name(commit, platform);
    let sums = dir.join(SUMS);
    let listed = listed_digest(&sums, &name)?;
    checked_file(&dir.join(name), &sums, &listed).map(drop)
}

/// Runs `work`, which blocks, on the runtime's blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, PublishError> + Send + 'static,
) -> Result<T, PublishError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(stopped) => Err(PublishError::Task(stopped.to_string())),
    }
}

/// The digest `dir`'s sums file lists for `name`, in lowercase hex.
fn listed_digest(sums: &Path, name: &str) -> Result<String, PublishError> {
    let text = std::fs::read_to_string(sums).map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => PublishError::NoSums {
            path: sums.to_owned(),
        },
        _ => PublishError::Io {
            path: sums.to_owned(),
            source,
        },
    })?;
    let mut listed = Vec::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let parsed = line
            .strip_suffix('\n')
            .and_then(|line| line.split_once("  "))
            .filter(|(digest, file)| is_sha256(digest) && !file.is_empty() && !file.contains('/'));
        let Some((digest, file)) = parsed else {
            return Err(PublishError::SumsLine {
                path: sums.to_owned(),
                line: index + 1,
            });
        };
        if file == name {
            listed.push(digest);
        }
    }
    let (path, name) = (sums.to_owned(), name.to_owned());
    match listed.as_slice() {
        [] => Err(PublishError::NotListed { path, name }),
        [one] => Ok((*one).to_owned()),
        _ => Err(PublishError::ListedTwice { path, name }),
    }
}

/// Whether `text` is 64 lowercase hex digits.
fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The bundle, opened, checked to hash to `listed` (`sums` is where it is listed) and rewound.
fn checked_file(bundle: &Path, sums: &Path, listed: &str) -> Result<File, PublishError> {
    let io_error = |source: io::Error| match source.kind() {
        io::ErrorKind::NotFound => PublishError::NoBundle {
            path: bundle.to_owned(),
        },
        _ => PublishError::Io {
            path: bundle.to_owned(),
            source,
        },
    };
    let mut file = File::open(bundle).map_err(io_error)?;
    let mut hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(READ, &mut file);
    loop {
        let chunk = reader.fill_buf().map_err(io_error)?;
        if chunk.is_empty() {
            break;
        }
        hasher.update(chunk);
        let hashed = chunk.len();
        reader.consume(hashed);
    }
    let actual = Digest::new(DigestFunction::Sha256, hasher.finalize().into(), 0).hash_hex();
    if actual != listed {
        return Err(PublishError::Digest {
            path: bundle.to_owned(),
            sums: sums.to_owned(),
            listed: listed.to_owned(),
            actual,
        });
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(file)
}

/// Reads `file` (the bundle at `path`) and sends each item to `send`, until the bundle ends or
/// the writer has gone (it stopped on an error of its own, which it reports).
fn hand_over(file: File, path: &Path, send: &mpsc::Sender<Item>) -> Result<(), PublishError> {
    let read = kbf_tree_bundle::read(BufReader::new(file), |item| {
        send.blocking_send(item).map_err(|_| ())
    });
    match read {
        Ok(()) | Err(ReadError::Stopped(())) => Ok(()),
        Err(ReadError::Bundle(source)) => Err(PublishError::Bundle {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Takes the facts and then the objects from `items`, checks the facts against `commit` and
/// `platform` and writes the objects to `store`.
async fn write_all(
    mut items: mpsc::Receiver<Item>,
    (store, retry): (&dyn LargeStore, &StartRetry),
    path: &Path,
    (commit, platform): (&str, &str),
    list: bool,
) -> Result<Published, PublishError> {
    let Some(Item::Facts(facts)) = items.recv().await else {
        return Err(PublishError::NoFacts {
            path: path.to_owned(),
        });
    };
    if facts.commit != commit {
        return Err(PublishError::Commit {
            path: path.to_owned(),
            got: facts.commit,
            want: commit.to_owned(),
        });
    }
    if facts.platform != platform {
        return Err(PublishError::Platform {
            path: path.to_owned(),
            got: facts.platform,
            want: platform.to_owned(),
        });
    }
    let (mut written, mut held) = (0, 0);
    let mut count = |was_written: bool| match was_written {
        true => written += 1,
        false => held += 1,
    };
    let mut taking = Taking {
        facts: &facts,
        path,
        list,
        manifests: BTreeMap::new(),
        root: None,
    };
    // Each object is taken in the bundle's order; its length check and write run beside those
    // of up to `IN_FLIGHT - 1` others. The root is held back, and written below once every other
    // object is in the store. A loop rather than stream combinators: a closure that returns a
    // future borrowing the store makes `publish`'s future one that is `Send` for no lifetime the
    // frontend can box it with.
    let mut in_flight = FuturesUnordered::new();
    let mut read_all = false;
    loop {
        tokio::select! {
            // Taken first, so the calls in flight are filled before any is waited on.
            biased;
            item = items.recv(), if !read_all && in_flight.len() < IN_FLIGHT => match item {
                Some(Item::Object { sha256, bytes }) => {
                    if let Some((digest, bytes)) = taking.take(&sha256, bytes)? {
                        in_flight.push(put_owned(store, retry, digest, bytes));
                    }
                }
                _ => read_all = true,
            },
            Some(done) = in_flight.next(), if !in_flight.is_empty() => count(done?),
            else => break,
        }
    }
    let Some((base, root, bytes)) = taking.root else {
        return Err(PublishError::NoRoot {
            path: path.to_owned(),
            root: facts.root,
        });
    };
    count(put_new(store, retry, &root, bytes).await?);
    Ok(Published {
        base,
        root,
        facts,
        written,
        held,
    })
}

/// What [`write_all`] keeps of the bundle as it takes each object in the bundle's order: the
/// objects that may be manifests (to list the tree from), and the root, checked and held back.
struct Taking<'a> {
    facts: &'a Facts,
    path: &'a Path,
    list: bool,
    manifests: BTreeMap<String, Bytes>,
    /// The base tree, the root's digest and its bytes, once the bundle has reached the root.
    root: Option<(BaseTree, Digest, Bytes)>,
}

impl Taking<'_> {
    /// Takes the object `sha256`, of `bytes`: the object to write now, or `None` for the root,
    /// which is read as a base tree (and listed, with `list`) and held back.
    fn take(
        &mut self,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<Option<(Digest, Bytes)>, PublishError> {
        let digest = Digest::new(DigestFunction::Sha256, hash_of(sha256), bytes.len() as u64);
        let bytes = Bytes::from(bytes);
        if self.list && bytes.len() <= MAX_MANIFEST_BYTES && bytes.starts_with(MANIFEST_HEAD) {
            self.manifests.insert(sha256.to_owned(), bytes.clone());
        }
        if sha256 != self.facts.root {
            return Ok(Some((digest, bytes)));
        }
        // Before it is written: a root that is no base tree is never named in the store.
        let facts = BaseFacts {
            entries: self.facts.entries,
            // A depth no platform's `usize` holds is one no tree passes the limits with.
            depth: usize::try_from(self.facts.depth).unwrap_or(usize::MAX),
        };
        let manifests = &self.manifests;
        let base = BaseTree::new(&bytes, facts)
            .and_then(|base| match self.list {
                true => base.listed(|manifest| match manifests.get(&manifest.to_string()) {
                    Some(bytes) => Ok(bytes.to_vec()),
                    None => Err("not in the bundle"),
                }),
                false => Ok(base),
            })
            .map_err(|source| PublishError::Base {
                path: self.path.to_owned(),
                source,
            })?;
        self.manifests.clear();
        self.root = Some((base, digest, bytes));
        Ok(None)
    }
}

/// [`put_new`] of a `digest` it owns, so that the calls in flight hold nothing of the loop's.
async fn put_owned(
    store: &dyn LargeStore,
    retry: &StartRetry,
    digest: Digest,
    bytes: Bytes,
) -> Result<bool, PublishError> {
    put_new(store, retry, &digest, bytes).await
}

/// Writes the object `bytes` (of `digest`) to its key unless the store holds it; whether it was
/// written. The length check and the write are made again, as `retry` says, while the store
/// answers either with an error it retries.
async fn put_new(
    store: &dyn LargeStore,
    retry: &StartRetry,
    digest: &Digest,
    bytes: Bytes,
) -> Result<bool, PublishError> {
    let key = large_key(digest);
    let attempt = |_| put_once(store, &key, digest.size_bytes, bytes.clone());
    let retried = |error: &PublishError| matches!(error, PublishError::Store { source, .. } if retriable(source));
    let written = retry.run(key.as_str(), retried, attempt).await;
    written.map_err(|ended| match ended {
        Ended::Refused(error) => error,
        Ended::GaveUp(gave_up) => PublishError::GaveUp(Box::new(gave_up)),
    })
}

/// One attempt of [`put_new`]: the length check of `key`, and the write of `bytes` (`size`
/// long) if the key is absent.
async fn put_once(
    store: &dyn LargeStore,
    key: &kbf_objstore::ObjectKey,
    size: u64,
    bytes: Bytes,
) -> Result<bool, PublishError> {
    let failed = |call| {
        move |source| PublishError::Store {
            key: key.to_string(),
            call,
            source,
        }
    };
    match store.len(key).await.map_err(failed("length check"))? {
        Some(held) if held == size => Ok(false),
        Some(held) => Err(PublishError::Length {
            key: key.to_string(),
            held,
            want: size,
        }),
        None => {
            let body = stream::once(async move { Ok(bytes) }).boxed();
            match store.put(key, size, body).await {
                Ok(()) => Ok(true),
                Err(ObjectStoreError::AlreadyExists(_)) => Ok(false),
                Err(source) => Err(failed("write")(source)),
            }
        }
    }
}

/// The 32 bytes of the 64 lowercase hex digits `hex` (a name [`kbf_tree_bundle::read`] checked).
fn hash_of(hex: &str) -> [u8; 32] {
    let nibble = |digit: u8| match digit {
        b'0'..=b'9' => digit - b'0',
        _ => digit - b'a' + 10,
    };
    let mut hash = [0; 32];
    for (byte, pair) in hash.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *byte = pair
            .iter()
            .fold(0, |sum, digit| (sum << 4) | nibble(*digit));
    }
    hash
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::future::BoxFuture;
    use kbf_objstore::{BodyStream, ObjectKey, ObjectStoreError};
    use kbf_tree_bundle::{Facts, Item};
    use kbf_types::{Digest, DigestFunction};
    use sha2::{Digest as _, Sha256};
    use tierstore::MAX_MANIFEST_BYTES;
    use tokio::sync::mpsc;

    use super::{IN_FLIGHT, MANIFEST_HEAD, PublishError, Taking, blocking, write_all};
    use crate::large_backfill::LargeStore;
    use crate::start_retry::StartRetry;

    /// A store that holds every object it is asked about (each one byte long) and counts the
    /// length checks in flight at once: a check, once begun, lets the runtime run every other
    /// call that is ready before it answers. It takes no write.
    #[derive(Default)]
    struct Counting {
        in_flight: AtomicUsize,
        most: AtomicUsize,
        asked: AtomicUsize,
    }

    impl LargeStore for Counting {
        fn len<'a>(
            &'a self,
            _key: &'a ObjectKey,
        ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>> {
            Box::pin(async move {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                self.asked.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(1))
            })
        }

        fn put<'a>(
            &'a self,
            _key: &'a ObjectKey,
            _len: u64,
            _body: BodyStream,
        ) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
            Box::pin(async { Err(ObjectStoreError::Unsupported("writes")) })
        }
    }

    /// Asserts that the objects' length checks are made `IN_FLIGHT` at a time, not one after
    /// another: with every object of the bundle ready, as many checks as that are begun before the
    /// first answers, and each object is checked once. The bundle names a root it does not hold,
    /// so the publish then ends `NoRoot`. Catches: a publish that makes its thousands of calls
    /// one at a time, which held a frontend's start (and its health check) for tens of minutes
    /// while the store was busy, until the orchestrator rolled the release back.
    #[tokio::test]
    async fn the_length_checks_are_made_in_flight_at_once() {
        let objects = u8::try_from(IN_FLIGHT * 2 + 3).expect("a byte");
        let (send, receive) = mpsc::channel(usize::from(objects) + 1);
        let facts = Facts {
            commit: "c".to_owned(),
            platform: "p".to_owned(),
            root: "ab".repeat(32),
            entries: 0,
            depth: 0,
            normalised: Vec::new(),
        };
        send.send(Item::Facts(facts)).await.expect("sent");
        for n in 0..objects {
            let hash = Sha256::digest([n]).into();
            let sha256 = Digest::new(DigestFunction::Sha256, hash, 0).hash_hex();
            let item = Item::Object {
                sha256,
                bytes: vec![n],
            };
            send.send(item).await.expect("sent");
        }
        drop(send);
        let store = Counting::default();
        let asked: &dyn LargeStore = &store;
        let once = StartRetry::new(Duration::ZERO);

        let ended = write_all(
            receive,
            (asked, &once),
            Path::new("bundle"),
            ("c", "p"),
            false,
        )
        .await;

        assert!(
            matches!(ended, Err(PublishError::NoRoot { .. })),
            "{ended:?}"
        );
        assert_eq!(store.asked.load(Ordering::SeqCst), usize::from(objects));
        assert_eq!(store.most.load(Ordering::SeqCst), IN_FLIGHT);
    }

    /// Asserts that a blocking task that panics is an error naming it, not a panic of the start.
    /// Catches: a join failure unwrapped.
    #[tokio::test]
    async fn a_blocking_task_that_panics_is_an_error() {
        let stopped = blocking::<()>(|| panic!("the work")).await;

        let Err(PublishError::Task(why)) = stopped else {
            panic!("not a task error: {stopped:?}");
        };
        assert!(why.contains("panic"), "{why}");
    }

    /// Asserts that, listing, an object that begins as a manifest does is kept to list the tree
    /// from up to the length a manifest may be and not one byte past it, and either is handed on
    /// to be written. Catches: a bound that keeps an object no manifest can be (which holds it in
    /// memory for nothing), or one that drops a manifest of the largest length.
    #[test]
    fn a_manifest_like_object_is_kept_up_to_the_manifest_limit_only() {
        let facts = Facts {
            commit: "c".to_owned(),
            platform: "p".to_owned(),
            root: "ab".repeat(32),
            entries: 0,
            depth: 0,
            normalised: Vec::new(),
        };
        let mut taking = Taking {
            facts: &facts,
            path: Path::new("bundle"),
            list: true,
            manifests: std::collections::BTreeMap::new(),
            root: None,
        };
        let like = |len: usize| {
            let mut bytes = MANIFEST_HEAD.to_vec();
            bytes.resize(len, b' ');
            bytes
        };
        let (small, large) = ("01".repeat(32), "02".repeat(32));

        let kept = taking.take(&small, like(MANIFEST_HEAD.len() + 1));
        let passed_over = taking.take(&large, like(MAX_MANIFEST_BYTES + 1));

        assert!(matches!(kept, Ok(Some(_))), "{kept:?}");
        let Ok(Some((digest, bytes))) = passed_over else {
            panic!("not handed on: {passed_over:?}");
        };
        assert_eq!(digest.size_bytes, MAX_MANIFEST_BYTES as u64 + 1);
        assert_eq!(bytes.len(), MAX_MANIFEST_BYTES + 1);
        let names: Vec<&String> = taking.manifests.keys().collect();
        assert_eq!(names, [&small]);
        assert!(taking.root.is_none());
    }
}
