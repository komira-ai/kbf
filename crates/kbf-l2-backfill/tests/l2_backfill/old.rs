//! Runs of the pass over the older manifests (`--scope old-manifests`) over an in-memory store
//! and pack index: what it counts and deletes, and everything it keeps.

use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::support::{NOW_SECS, Ran, World, says, sha_hex};

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(86_400);

/// A version 1 manifest of one symlink named `name`, as kbf writes one.
fn v1(name: &str) -> Vec<u8> {
    format!(r#"{{"v":1,"children":[{{"name":"{name}","kind":"symlink","target":"t"}}]}}"#)
        .into_bytes()
}

/// Objects of under 21 bytes, named by `tag`.
fn named(tag: &str, count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|at| format!("{tag} object {at}").into_bytes())
        .collect()
}

/// 100 bytes that are no manifest.
fn blob_of(byte: u8) -> Vec<u8> {
    vec![byte; 100]
}

fn old(world: &World, more: &[&str]) -> Ran {
    let mut flags = vec!["--scope", "old-manifests"];
    flags.extend_from_slice(more);
    world.run(&flags)
}

fn apply(world: &World, more: &[&str]) -> Ran {
    let mut flags = vec!["--mode", "apply"];
    flags.extend_from_slice(more);
    old(world, &flags)
}

fn ok(ran: &Ran) {
    assert_eq!(ran.code, 0, "{}", ran.err);
}

fn id(n: u64) -> String {
    format!("{n:064x}")
}

fn len_of(world: &World, key: &str) -> usize {
    world.runtime.block_on(world.store.bytes(key)).len()
}

fn deleted(world: &World) -> Vec<String> {
    world.store.deleted.lock().expect("lock").clone()
}

/// The older manifests of the set the first tests share, and the keys that must stay.
struct Set {
    manifests: Vec<String>,
    bytes: usize,
    kept: Vec<String>,
}

/// Two version 1 manifests and a version 2 list with no new manifest, all a day old; a list with
/// its new manifest; a whole object of 100 bytes; the small file objects the lists name; and a
/// whole object with the bytes of a version 1 manifest that the pack index records as a pack.
fn the_set(world: &World) -> Set {
    let a = world.old_object(&v1("a"), DAY);
    let b = world.old_object(&v1("b"), DAY);
    let list = world.tree_unrecorded(&named("t", 2));
    let list_key = format!("cas/l/{}", list.hex());
    world.written_ago(&list_key, DAY);
    let with = world.tree_unrecorded(&named("m", 1));
    let with_key = format!("cas/l/{}", with.hex());
    world.written_ago(&with_key, DAY);
    let new_manifest = format!("cas/l2/{}", with.hex());
    world.put(&new_manifest, b"the new manifest");
    let blob = world.old_object(&blob_of(b'x'), DAY);
    let packed = world.old_object(&v1("packed"), DAY);
    world.live_pack(&packed);
    let bytes = v1("a").len() + v1("b").len() + len_of(world, &list_key);
    let mut kept = vec![with_key, new_manifest, blob, packed];
    kept.extend(list.objects);
    kept.extend(with.objects);
    let mut manifests = vec![a, b, list_key];
    manifests.sort();
    Set {
        manifests,
        bytes,
        kept,
    }
}

/// Asserts that a dry run counts the version 1 manifests and version 2 lists with no new
/// manifest beside them, and their bytes, and deletes nothing: the list with its new manifest,
/// the small objects, the whole object and the one the index records as a pack are counted
/// apart.
#[test]
fn a_dry_run_counts_the_older_manifests_and_their_bytes_and_deletes_nothing() {
    let world = World::new("old-dry");
    let set = the_set(&world);

    let ran = old(&world, &[]);

    ok(&ran);
    says(&ran.out, "dry run, nothing was written");
    says(
        &ran.out,
        "old manifests: cas/l keys 9, with new manifest 1, not ids 0, too small 3, \
         too large 0, no time 0, written within 60 minutes 0, blobs 1, probed 5, \
         not manifests 1, all handled true",
    );
    says(&ran.out, "old manifests found: v1 manifests 2, v2 lists 1");
    says(
        &ran.out,
        &format!(
            "old manifests would delete 3 ({} bytes), deleted 0 (0 bytes), gone 0, failed 0",
            set.bytes
        ),
    );
    assert!(deleted(&world).is_empty());
    for key in set.manifests.iter().chain(&set.kept) {
        assert!(world.holds(key), "{key}");
    }
    assert!(!ran.out.contains("\nbackfill: "), "no backfill pass");
}

/// Asserts that an apply deletes exactly the older manifests a dry run counted, with their
/// bytes, and keeps everything else: the list with its new manifest and the new manifest, the
/// objects the lists name, the whole object, and the object the pack index records as a pack.
#[test]
fn an_apply_deletes_what_the_dry_run_counted_and_keeps_blobs_packs_and_new_manifests() {
    let world = World::new("old-apply");
    let set = the_set(&world);
    ok(&old(&world, &[]));

    let ran = apply(&world, &[]);

    ok(&ran);
    says(&ran.out, "kbf-l2-backfill: apply");
    says(
        &ran.out,
        &format!(
            "old manifests would delete 0 (0 bytes), deleted 3 ({} bytes), gone 0, failed 0",
            set.bytes
        ),
    );
    assert_eq!(deleted(&world), set.manifests);
    for key in &set.manifests {
        assert!(!world.holds(key), "{key} is deleted");
    }
    for key in &set.kept {
        assert!(world.holds(key), "{key} is kept");
    }

    let again = apply(&world, &[]);

    ok(&again);
    says(
        &again.out,
        "old manifests found: v1 manifests 0, v2 lists 0",
    );
    assert_eq!(deleted(&world).len(), 3, "nothing more is deleted");
}

/// Asserts the window: an object written less than `--older-than-minutes` before the run's start
/// (by a second, or after the start) is kept as recent, one written exactly that long before is
/// deleted, an object the listing gives no time for is kept, and a longer window keeps what the
/// default one deletes.
#[test]
fn an_object_written_within_the_window_or_with_no_time_is_kept() {
    let world = World::new("old-window");
    let edge = world.old_object(&v1("edge"), HOUR);
    let inside = world.old_object(&v1("inside"), HOUR - Duration::from_secs(1));
    let later = world.old_object(&v1("later"), Duration::ZERO);
    let at = (NOW_SECS + 60) * 1000;
    world
        .store
        .times
        .lock()
        .expect("lock")
        .insert(later.clone(), at);
    let untimed = format!("cas/l/{}", sha_hex(&v1("untimed")));
    world.put(&untimed, &v1("untimed"));

    let longer = apply(&world, &["--older-than-minutes", "61"]);

    ok(&longer);
    says(
        &longer.out,
        "no time 1, written within 61 minutes 3, blobs 0, probed 0",
    );
    assert!(deleted(&world).is_empty());

    let ran = apply(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "no time 1, written within 60 minutes 2, blobs 0, probed 1",
    );
    assert_eq!(deleted(&world), vec![edge.clone()]);
    for key in [&inside, &later, &untimed] {
        assert!(world.holds(key), "{key}");
    }
}

/// Asserts that a window under an hour is refused before anything is read.
#[test]
fn a_window_under_sixty_minutes_is_refused() {
    let world = World::new("old-short");
    world.old_object(&v1("a"), DAY);

    let ran = apply(&world, &["--older-than-minutes", "59"]);

    assert_eq!(ran.code, 2);
    says(&ran.err, "--older-than-minutes");
    assert_eq!(world.store.pages.load(Ordering::SeqCst), 0);
    assert!(deleted(&world).is_empty());
}

/// Asserts that what only looks like a manifest is kept: bytes that begin a version 1 manifest
/// and are not one, a version 1 manifest under a key that is not its SHA-256, bytes that begin
/// with the magic of a version 2 list and are not one, a whole object, an object too small or
/// too large to be a manifest, and a name that is not an id.
#[test]
fn objects_that_only_look_like_manifests_are_kept() {
    let world = World::new("old-lookalike");
    let half = br#"{"v":1,"nope":"not a manifest"}"#;
    let mut junk = b"TSTREE\0\0".to_vec();
    junk.extend([7_u8; 100]);
    let mut keys = vec![
        world.old_object(half, DAY),
        world.old_object(&junk, DAY),
        world.old_object(&blob_of(b'y'), DAY),
        world.old_object(b"{\"v\":1,", DAY),
    ];
    let elsewhere = format!("cas/l/{}", id(7));
    world.put(&elsewhere, &v1("moved"));
    world.written_ago(&elsewhere, DAY);
    let huge = world.old_object(&v1("huge"), DAY);
    let over = tierstore::MAX_TREE_LIST_BYTES as u64 + 1;
    world
        .store
        .sizes
        .lock()
        .expect("lock")
        .insert(huge.clone(), over);
    world.put("cas/l/not-an-id", &v1("x"));
    keys.extend([elsewhere, huge, "cas/l/not-an-id".to_owned()]);

    let ran = apply(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "old manifests: cas/l keys 7, with new manifest 0, not ids 1, too small 1, \
         too large 1, no time 0, written within 60 minutes 0, blobs 0, probed 4, \
         not manifests 4, all handled true",
    );
    says(&ran.out, "old manifests found: v1 manifests 0, v2 lists 0");
    assert!(deleted(&world).is_empty());
    for key in &keys {
        assert!(world.holds(key), "{key}");
    }
}

/// Asserts that a call that fails keeps its object, is listed as a problem, and ends the run with
/// status 1 after the others are done: the first read, the whole read and the delete.
#[test]
fn a_failed_read_or_delete_keeps_the_object_and_ends_with_status_1() {
    let world = World::new("old-failed");
    let probe = world.old_object(&v1("probe"), DAY);
    let whole = world.old_object(&v1("whole"), DAY);
    let delete = world.old_object(&v1("delete"), DAY);
    let fine = world.old_object(&v1("fine"), DAY);
    world
        .store
        .fail_read
        .lock()
        .expect("lock")
        .insert(probe.clone());
    world
        .store
        .fail_whole
        .lock()
        .expect("lock")
        .insert(whole.clone());
    world
        .store
        .fail_delete
        .lock()
        .expect("lock")
        .insert(delete.clone());
    let report = world.path("r.json");

    let ran = apply(&world, &["--report-json", &report.to_string_lossy()]);

    assert_eq!(ran.code, 1);
    says(
        &ran.err,
        "3 older manifests failed and are kept (see the report)",
    );
    says(&ran.out, "deleted 1 (");
    says(&ran.out, "failed 3");
    says(&ran.out, "old manifests problems listed 3");
    says(
        &ran.out,
        &format!("{} failed: reading the first bytes of {probe}", &probe[6..]),
    );
    says(
        &ran.out,
        &format!("{} failed: reading {whole}", &whole[6..]),
    );
    says(
        &ran.out,
        &format!("{} failed: deleting {delete}", &delete[6..]),
    );
    assert!(!world.holds(&fine));
    for key in [&probe, &whole, &delete] {
        assert!(world.holds(key), "{key}");
    }
    let json = std::fs::read_to_string(&report).expect("a report file");
    says(&json, "\"failed\": 3");
}

/// Asserts that a pack index that cannot be asked keeps every manifest: none is read whole or
/// deleted, and the run ends with status 1.
#[test]
fn a_pack_index_that_fails_keeps_every_manifest() {
    let world = World::new("old-index");
    let a = world.old_object(&v1("a"), DAY);
    world.index.fail_pack.store(true, Ordering::SeqCst);

    let ran = apply(&world, &[]);

    assert_eq!(ran.code, 1);
    says(&ran.out, &format!("failed: asking the pack index for {a}"));
    assert!(world.holds(&a));
    assert!(deleted(&world).is_empty());
    let whole_reads = world.store.read_sizes.lock().expect("lock").clone();
    assert_eq!(whole_reads, vec![8], "only the first bytes are read");
}

/// Asserts that an object the store no longer has when its first bytes or its whole are read is
/// counted gone, and the run ends well.
#[test]
fn an_object_gone_when_read_is_counted_gone() {
    let world = World::new("old-gone");
    let first = world.old_object(&v1("first"), DAY);
    let second = world.old_object(&v1("second"), DAY);
    world.store.vanish_probe.lock().expect("lock").insert(first);
    world.store.vanish_read.lock().expect("lock").insert(second);

    let ran = apply(&world, &[]);

    ok(&ran);
    says(&ran.out, "deleted 0 (0 bytes), gone 2, failed 0");
    assert!(deleted(&world).is_empty());
}

/// Asserts that a listing that fails ends the pass with status 1, the report printed with what
/// was done and saying the pass did not finish.
#[test]
fn a_failed_listing_ends_the_pass_with_status_1() {
    let world = World::new("old-listing");
    world.old_object(&v1("a"), DAY);
    world
        .store
        .fail_list
        .lock()
        .expect("lock")
        .insert("cas/l2/".to_owned());

    let ran = apply(&world, &[]);

    assert_eq!(ran.code, 1);
    says(&ran.err, "listing cas/l2/");
    says(&ran.out, "old manifests: cas/l keys 1,");
    says(&ran.out, "all handled false");
    assert!(deleted(&world).is_empty());
}

/// Asserts that `--limit-trees` stops the pass after that many manifests with the last id in the
/// report, and that `--start-after` that id goes on with the rest.
#[test]
fn the_limit_stops_the_pass_and_start_after_goes_on() {
    let world = World::new("old-limit");
    let mut keys: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|name| world.old_object(&v1(name), DAY))
        .collect();
    keys.sort();

    let first = apply(&world, &["--limit-trees", "1"]);

    ok(&first);
    let id = &keys[0][6..];
    says(&first.out, "deleted 1 (");
    says(&first.out, &format!("last key {id}"));
    says(&first.out, "all handled false");

    let rest = apply(&world, &["--start-after", id]);

    ok(&rest);
    says(&rest.out, "deleted 2 (");
    says(&rest.out, "all handled true");
    assert_eq!(deleted(&world), keys);
}

/// Asserts the pace: at 10 a second, each read of first bytes and each delete after the first
/// call waits 100 ms; a dry run waits only between reads.
#[test]
fn the_reads_and_deletes_are_paced() {
    let world = World::new("old-pace");
    world.old_object(&v1("a"), DAY);
    world.old_object(&v1("b"), DAY);

    ok(&old(&world, &["--trees-per-second", "10"]));

    assert_eq!(world.naps.waits(), vec![Duration::from_millis(100)]);

    ok(&apply(&world, &["--trees-per-second", "10"]));

    assert_eq!(world.naps.waits(), vec![Duration::from_millis(100); 4]);
}

/// Asserts the report file, byte for byte, of a dry run over one version 1 manifest.
#[test]
fn the_report_json_is_exactly_the_counts() {
    let world = World::new("old-golden");
    let bytes = v1("a");
    let key = world.old_object(&bytes, DAY);
    let path = world.path("r.json");

    ok(&old(&world, &["--report-json", &path.to_string_lossy()]));

    let expected = format!(
        r#"{{
  "mode": "dry-run",
  "backfill": null,
  "old_manifests": {{
    "older_than_minutes": 60,
    "keys_listed": 1,
    "keys_not_ids": 0,
    "with_new_manifest": 0,
    "too_small": 0,
    "too_large": 0,
    "no_time": 0,
    "recent": 0,
    "blobs": 0,
    "probed": 1,
    "not_manifests": 0,
    "gone": 0,
    "v1_manifests": 1,
    "v2_lists": 0,
    "would_delete": 1,
    "would_delete_bytes": {},
    "deleted": 0,
    "deleted_bytes": 0,
    "failed": 0,
    "last_key": "{}",
    "finished": true,
    "problems": []
  }},
  "audit": null
}}"#,
        bytes.len(),
        &key[6..]
    );
    assert_eq!(std::fs::read_to_string(&path).expect("a report"), expected);
}

/// Asserts that a sample cannot be asked of the pass over the older manifests, which is a run of
/// its own.
#[test]
fn a_sample_is_refused_with_the_pass_over_the_older_manifests() {
    let world = World::new("old-audit");
    let out = world.path("keys.txt");

    let ran = old(&world, &["--audit-keys-out", &out.to_string_lossy()]);

    assert_eq!(ran.code, 2);
    says(
        &ran.err,
        "--audit-keys-out: not with --scope old-manifests, a run of its own",
    );
    assert!(!out.exists());
}

/// Asserts that an object that begins a version 1 manifest and is over the longest one a reader
/// takes (64 MiB) is kept without being read whole.
#[test]
fn an_object_over_the_longest_manifest_is_kept_unread() {
    let world = World::new("old-long");
    let key = world.old_object(&v1("long"), DAY);
    let over = tierstore::MAX_MANIFEST_BYTES as u64 + 1;
    world
        .store
        .sizes
        .lock()
        .expect("lock")
        .insert(key.clone(), over);

    let ran = apply(&world, &[]);

    ok(&ran);
    says(&ran.out, "probed 1, not manifests 1, all handled true");
    assert!(world.holds(&key));
    assert!(deleted(&world).is_empty());
    let reads = world.store.read_sizes.lock().expect("lock").clone();
    assert_eq!(reads, vec![8], "only the first bytes are read");
}
