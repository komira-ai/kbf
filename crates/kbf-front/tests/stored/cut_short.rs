//! A large blob's object that a store kept cut short: SeaweedFS 4.54 keeps a streamed put that
//! names no digest as the bytes that came before its body failed (0 of them when it failed before
//! the first), under a key no create-only write can then replace, so the index can name an
//! object that is not the blob. Each test runs the frontend over [`Seaweed`], a store that keeps
//! such a put as SeaweedFS does and, for a put that names its digest, refuses a body that is not
//! it and replaces an object of another length, as the S3 store's content-bound write does. The
//! rig's manual clock is the index's and the packs' clock.

use std::sync::Arc;
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use kbf_front::{PackSettings, large_key};
use kbf_objstore::{
    BodyStream, ByteRange, Capabilities, ContentBoundPut, KeyPrefix, ListPage, ListToken,
    ObjectKey, ObjectStore, ObjectStoreError, PageSize,
};
use kbf_pack::{CONFIRM_AFTER, MIN_AGE};
use kbf_pack_index::{NewPack, PackBlob, PackIndex as _};
use kbf_proto::google::bytestream::WriteRequest;
use kbf_proto::reapi::{self, ActionResult, OutputFile};
use kbf_types::Digest;
use tonic::Code;

use crate::bytestream::{pieces, read, read_name, upload_name, write};
use crate::cas::missing;
use crate::rig::{Rig, SMALL, blob_len, index_form};
use crate::support::Spy;

/// A store as SeaweedFS 4.54 is, keeping its objects in a [`Spy`].
struct Seaweed {
    spy: Arc<Spy>,
}

impl Seaweed {
    /// Keeps `bytes` under `key` as the object of a put that ended early, if the key has none.
    async fn keep(&self, key: &ObjectKey, bytes: Bytes) {
        let _ = self.spy.put_new(key, bytes, None).await;
    }
}

impl ObjectStore for Seaweed {
    fn capabilities(&self) -> Capabilities {
        self.spy.capabilities()
    }

    async fn put_new(
        &self,
        key: &ObjectKey,
        body: Bytes,
        retain_until: Option<SystemTime>,
    ) -> Result<(), ObjectStoreError> {
        self.spy.put_new(key, body, retain_until).await
    }

    /// A put that names no digest: the bytes that came are kept, however the body ended.
    async fn put_stream(
        &self,
        key: &ObjectKey,
        _len: u64,
        mut body: BodyStream,
    ) -> Result<(), ObjectStoreError> {
        let mut came = BytesMut::new();
        while let Some(piece) = body.next().await {
            match piece {
                Ok(piece) => came.extend_from_slice(&piece),
                Err(error) => {
                    self.keep(key, came.freeze()).await;
                    return Err(error);
                }
            }
        }
        self.spy.put_new(key, came.freeze(), None).await
    }

    /// A put that names its digest: an object of `len` bytes under the key is kept and the body
    /// is not read; a body that is not `len` bytes of `sha256` is refused 400 and nothing is
    /// kept; an object of another length is replaced.
    async fn put_stream_content_bound(
        &self,
        key: &ObjectKey,
        len: u64,
        mut body: BodyStream,
        sha256: [u8; 32],
    ) -> Result<ContentBoundPut, ObjectStoreError> {
        let held = self.spy.len(key).await?;
        if held == Some(len) {
            return Ok(ContentBoundPut::Existed);
        }
        let mut came = BytesMut::new();
        while let Some(piece) = body.next().await {
            came.extend_from_slice(&piece?);
        }
        let came = came.freeze();
        if came.len() as u64 != len || kbf_segments::sha256(&came).hash != sha256 {
            return Err(ObjectStoreError::Service {
                status: 400,
                code: "BadDigest".to_owned(),
                message: "the body is not its digest".to_owned(),
            });
        }
        match held {
            None => {
                self.spy.put_new(key, came, None).await?;
                Ok(ContentBoundPut::Created)
            }
            Some(size) => {
                self.spy.delete(key).await?;
                self.spy.put_new(key, came, None).await?;
                Ok(ContentBoundPut::Replaced { size })
            }
        }
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        range: ByteRange,
    ) -> Result<Bytes, ObjectStoreError> {
        self.spy.get_range(key, range).await
    }

    async fn len(&self, key: &ObjectKey) -> Result<Option<u64>, ObjectStoreError> {
        self.spy.len(key).await
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), ObjectStoreError> {
        self.spy.delete(key).await
    }

    async fn list(
        &self,
        prefix: &KeyPrefix,
        after: Option<&ListToken>,
        max_keys: PageSize,
    ) -> Result<ListPage, ObjectStoreError> {
        self.spy.list(prefix, after, max_keys).await
    }
}

/// The frontend with no storage node over [`Seaweed`], whose objects the rig's store holds.
async fn rig() -> Rig {
    let store = Arc::new(Spy::new());
    let front = Arc::new(Seaweed {
        spy: Arc::clone(&store),
    });
    let settings = PackSettings {
        max_blob_bytes: SMALL,
        ..PackSettings::default()
    };
    Rig::in_front_of(store, front, settings).await
}

/// Records the object under the key of `digest` as the pack of that one blob, as a write would.
fn record(rig: &Rig, digest: &Digest) {
    rig.index
        .record_pack(&NewPack {
            key: large_key(digest),
            writer: "test".to_owned(),
            size: digest.size_bytes,
            blobs: vec![PackBlob {
                digest: index_form(digest),
                offset: 0,
            }],
        })
        .expect("recorded");
}

fn proto(digest: &Digest) -> reapi::Digest {
    reapi::Digest {
        hash: digest.hash_hex(),
        size_bytes: digest.size_bytes as i64,
    }
}

/// The result a client gets for `action`, or its status code.
async fn get(rig: &Rig, action: &Digest) -> Result<ActionResult, Code> {
    use kbf_proto::reapi::GetActionResultRequest;
    use kbf_proto::reapi::action_cache_client::ActionCacheClient;
    let asked = GetActionResultRequest {
        action_digest: Some(proto(action)),
        ..GetActionResultRequest::default()
    };
    let got = ActionCacheClient::new(rig.front.clone())
        .get_action_result(asked)
        .await;
    got.map(tonic::Response::into_inner).map_err(|s| s.code())
}

/// A result whose one output file is `output`.
fn names(output: &Digest) -> ActionResult {
    ActionResult {
        output_files: vec![OutputFile {
            path: "out".to_owned(),
            digest: Some(proto(output)),
            ..OutputFile::default()
        }],
        ..ActionResult::default()
    }
}

/// Asserts that a large upload whose client stops part way (its stream ends without
/// `finish_write` after 2000 of 5000 bytes) leaves no object under the blob's key, though the
/// store keeps the bytes of a put that names no digest, and that the next upload of the blob is
/// stored, held and read back whole. Catches a put of a large blob that does not name its digest:
/// the store keeps what came under the key (here 0 bytes: the body hands each piece on one
/// behind), and every later upload is refused.
#[tokio::test]
async fn a_large_upload_cut_short_leaves_no_object_and_the_next_one_is_stored() {
    let rig = rig().await;
    let (digest, bytes) = blob_len(5000, 31);
    let cut = vec![WriteRequest {
        resource_name: upload_name(&digest),
        write_offset: 0,
        finish_write: false,
        data: bytes[..2000].to_vec(),
    }];

    let refused = write(&rig, cut).await;
    let left = rig.store.held(&large_key(&digest)).await;
    let again = write(&rig, pieces(&digest, &bytes, 700)).await;

    assert_eq!(
        refused.expect_err("cut short").code(),
        Code::InvalidArgument
    );
    assert_eq!(left, None);
    assert_eq!(again.expect("stored"), 5000);
    assert_eq!(
        rig.store.held(&large_key(&digest)).await,
        Some(bytes.clone())
    );
    assert!(missing(&rig, &[digest]).await.expect("asked").is_empty());
    let read_back = read(&rig, &read_name(&digest), 0, 0).await.expect("held");
    assert_eq!(read_back, bytes.to_vec());
}

/// Asserts that an object of another length under a large blob's key, with no row, is replaced
/// by the blob's upload, which is then held and read back whole: the empty object a put cut
/// short before its first byte leaves, and one longer than the blob. Catches an upload that
/// refuses such an object for good ("not replaced"), so the blob can never be stored.
#[tokio::test]
async fn an_object_of_another_length_under_the_key_is_replaced_by_the_upload() {
    let rig = rig().await;
    let (empty, empty_bytes) = blob_len(5000, 32);
    let (long, long_bytes) = blob_len(5000, 33);
    rig.store.seed(&large_key(&empty), b"").await;
    rig.store.seed(&large_key(&long), &[7; 6000]).await;

    for (digest, bytes) in [(empty, empty_bytes), (long, long_bytes)] {
        let stored = write(&rig, pieces(&digest, &bytes, 700)).await;

        assert_eq!(stored.expect("replaced"), 5000);
        assert_eq!(
            rig.store.held(&large_key(&digest)).await,
            Some(bytes.clone())
        );
        assert!(missing(&rig, &[digest]).await.expect("asked").is_empty());
        let read_back = read(&rig, &read_name(&digest), 0, 0).await.expect("held");
        assert_eq!(read_back, bytes.to_vec());
    }
}

/// Asserts the loop of a large blob whose row names an empty object (a put cut short before its
/// first byte, then recorded): FindMissingBlobs says it is held the first time it finds the
/// object short, says it is missing when it finds it short again [`CONFIRM_AFTER`] later (the
/// index forgot it, counted as a forget of a lost pack), and the client's upload then replaces
/// the object and the blob is held and read back whole. A large blob whose object is whole stays
/// held throughout. Catches a FindMissingBlobs that answers from the row alone: the blob is held
/// for good, and no client ever uploads it again.
#[tokio::test]
async fn a_row_over_an_empty_object_is_missing_once_confirmed_and_the_upload_mends_it() {
    let rig = rig().await;
    let (short, short_bytes) = blob_len(5000, 34);
    let (whole, whole_bytes) = blob_len(5000, 35);
    rig.store.seed(&large_key(&short), b"").await;
    record(&rig, &short);
    write(&rig, pieces(&whole, &whole_bytes, 700))
        .await
        .expect("stored");
    rig.wait(MIN_AGE);

    let believed = missing(&rig, &[short, whole]).await.expect("asked");
    rig.wait(CONFIRM_AFTER);
    let reported = missing(&rig, &[short, whole]).await.expect("asked");
    let forgotten = rig.stored.packs().metrics().lost_forgotten.get();
    let stored = write(&rig, pieces(&short, &short_bytes, 700)).await;

    assert!(
        believed.is_empty(),
        "one short look forgets nothing: {believed:?}"
    );
    assert_eq!(reported, [short]);
    assert_eq!(forgotten, 1);
    assert_eq!(stored.expect("replaced"), 5000);
    assert!(
        missing(&rig, &[short, whole])
            .await
            .expect("asked")
            .is_empty()
    );
    let read_back = read(&rig, &read_name(&short), 0, 0).await.expect("held");
    assert_eq!(read_back, short_bytes.to_vec());
    let other = read(&rig, &read_name(&whole), 0, 0).await.expect("held");
    assert_eq!(other, whole_bytes.to_vec());
}

/// Asserts that an action-cache entry whose output is a large blob with an empty object under
/// its row is written and served while the frontend has found the object short only once (the
/// write's own check is that first look), and is a miss (NOT_FOUND: the client runs the action
/// again) on the lookup [`CONFIRM_AFTER`] later, with its output missing. Catches a hit check
/// that answers from the rows alone: the entry is served for good, and the client's reads of its
/// output fail every time.
#[tokio::test]
async fn an_action_result_whose_large_output_is_an_empty_object_becomes_a_miss() {
    let rig = rig().await;
    let (action, _) = blob_len(10, 36);
    let (output, _) = blob_len(5000, 37);
    rig.store.seed(&large_key(&output), b"").await;
    record(&rig, &output);
    rig.wait(MIN_AGE);

    let written = rig.stored.put_action_result(&action, &names(&output)).await;
    let believed = get(&rig, &action).await;
    rig.wait(CONFIRM_AFTER);
    let after = get(&rig, &action).await;

    assert!(written.is_ok(), "{written:?}");
    assert_eq!(believed, Ok(names(&output)));
    assert_eq!(after, Err(Code::NotFound));
    assert_eq!(missing(&rig, &[output]).await.expect("asked"), [output]);
}
