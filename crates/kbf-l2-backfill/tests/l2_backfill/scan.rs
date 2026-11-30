//! Runs of the scan of the bucket's tree lists (`--scope all-lists`) over an in-memory store and
//! pack index.

use std::sync::atomic::Ordering;
use std::time::Duration;

use kbf_pack_index::PackIndex as _;
use sha2::{Digest as _, Sha256};
use tierstore::MAX_TREE_LIST_BYTES;

use crate::support::{Ran, World, says, sha_hex};

/// Objects of under 64 bytes, named by `tag`.
fn named(tag: &str, count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|at| format!("{tag} object {at}").into_bytes())
        .collect()
}

/// 100 bytes that are not a list.
fn blob_of(byte: u8) -> Vec<u8> {
    vec![byte; 100]
}

/// 108 bytes that begin as a version 2 list does and are not one.
fn junk() -> Vec<u8> {
    let mut bytes = b"TSTREE\0\0".to_vec();
    bytes.extend([7_u8; 100]);
    bytes
}

fn scan(world: &World, more: &[&str]) -> Ran {
    let mut flags = vec!["--scope", "all-lists"];
    flags.extend_from_slice(more);
    world.run(&flags)
}

fn ok(ran: &Ran) {
    assert_eq!(ran.code, 0, "{}", ran.err);
}

fn id(n: u64) -> String {
    format!("{n:064x}")
}

/// Asserts that a dry run counts every list that has no sidecar, whether or not the pack index
/// has a row for it, by what the listing and an 8-byte read of each candidate say, and writes
/// and reads nothing else.
#[test]
fn a_dry_run_counts_the_lists_without_a_sidecar_and_reads_only_their_first_bytes() {
    let world = World::new("scan-dry");
    let a = world.tree_unrecorded(&named("a", 2));
    let b = world.tree_unrecorded(&named("b", 1));
    world.put(&format!("cas/l2/{}", b.hex()), b"sidecar");
    let (junk, plain, huge) = (junk(), blob_of(b'x'), blob_of(b'y'));
    for bytes in [&junk, &plain, &huge] {
        world.put(&format!("cas/l/{}", sha_hex(bytes)), bytes);
    }
    world.put("cas/l/not-an-id", b"x");
    world.put(&format!("cas/l/{}", "A".repeat(64)), b"x");
    let huge_key = format!("cas/l/{}", sha_hex(&huge));
    let over = MAX_TREE_LIST_BYTES as u64 + 1;
    world
        .store
        .sizes
        .lock()
        .expect("lock")
        .insert(huge_key, over);
    let mut ids = vec![a.hex(), b.hex()];
    ids.extend(
        a.objects
            .iter()
            .chain(&b.objects)
            .map(|k| k[6..].to_owned()),
    );
    ids.extend([&junk, &plain, &huge].map(|bytes| sha_hex(bytes)));
    let last = ids.iter().max().expect("ids");

    let ran = scan(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 10, with sidecar 1, not ids 2, too small 3, too large 1, probed 3, \
         not a list 1, lists 2, all handled true\n",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 2, list gone 0, object lost 0, failed 0\n",
    );
    says(
        &ran.out,
        &format!("scan objects read 0, bytes read 0, last key {last}\n"),
    );
    assert_eq!(world.store.calls(), (0, 3, 0));
    assert_eq!(*world.store.read_sizes.lock().expect("lock"), vec![8; 3]);
    assert!(!world.holds(&format!("cas/l2/{}", a.hex())));
    assert_eq!(world.store.pages.load(Ordering::SeqCst), 2);
}

/// Asserts that an apply writes the sidecar of a list no index row names, reads the objects it
/// names once, counts bytes that begin as a list and are not one as `not_a_list` (exit 0), and
/// does the same again without a failure.
#[test]
fn an_apply_writes_the_sidecar_of_a_list_with_no_row_and_a_junk_list_is_not_a_failure() {
    let world = World::new("scan-apply");
    let a = world.tree_unrecorded(&named("a", 2));
    let junk = junk();
    world.put(&format!("cas/l/{}", sha_hex(&junk)), &junk);
    assert!(world.unlisted().is_empty());

    let ran = scan(&world, &["--mode", "apply"]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 4, with sidecar 0, not ids 0, too small 2, too large 0, probed 2, \
         not a list 1, lists 2, all handled true\n",
    );
    says(
        &ran.out,
        "scan sidecars written 1, would write 0, list gone 0, object lost 0, failed 0\n",
    );
    let bytes: usize = named("a", 2).iter().map(Vec::len).sum();
    says(
        &ran.out,
        &format!("scan objects read 2, bytes read {bytes}, last key "),
    );
    assert!(world.holds(&format!("cas/l2/{}", a.hex())));
    let cells = world.index.object_cells(&a.objects).expect("cells");
    assert!(cells.iter().all(Option::is_some));

    let again = scan(&world, &["--mode", "apply"]);

    ok(&again);
    says(
        &again.out,
        "scan sidecars written 0, would write 0, list gone 0, object lost 0, failed 0\n",
    );
    says(&again.out, "with sidecar 1, not ids 0, too small 2");
    says(&again.out, "not a list 1, lists 1, all handled true");
}

/// Asserts that after an apply a dry run finds nothing left to write.
#[test]
fn a_dry_run_after_an_apply_would_write_nothing() {
    let world = World::new("scan-again");
    world.tree_unrecorded(&named("a", 2));
    ok(&scan(&world, &["--mode", "apply"]));
    let before = world.store.calls();

    let ran = scan(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 3, with sidecar 1, not ids 0, too small 2, too large 0, probed 0, \
         not a list 0, lists 0, all handled true\n",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 0, list gone 0, object lost 0, failed 0\n",
    );
    assert_eq!(world.store.calls(), before);
}

/// Asserts that a list whose bytes are not the id it is stored under is a failure, exit 1, that
/// writes no sidecar and is named in the report.
#[test]
fn a_list_stored_under_another_ids_name_fails_and_gets_no_sidecar() {
    let world = World::new("scan-sha");
    let a = world.tree_unrecorded(&named("a", 1));
    let bytes = runtime_bytes(&world, &format!("cas/l/{}", a.hex()));
    let wrong = id(5);
    world.put(&format!("cas/l/{wrong}"), &bytes);
    world.delete(&format!("cas/l/{}", a.hex()));

    let ran = scan(&world, &["--mode", "apply"]);

    assert_eq!(ran.code, 1);
    says(
        &ran.err,
        "kbf-l2-backfill: failed: 1 lists failed in the scan (see the report)",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 0, list gone 0, object lost 0, failed 1\n",
    );
    says(
        &ran.out,
        &format!("  {wrong} failed: the bytes of cas/l/{wrong} are not the tree it names\n"),
    );
    assert!(!world.holds(&format!("cas/l2/{wrong}")));
}

fn runtime_bytes(world: &World, key: &str) -> Vec<u8> {
    world.runtime.block_on(world.store.bytes(key))
}

/// Asserts that a list the store no longer has when it is read is counted gone, exit 0, whether
/// it vanished before its first bytes or after.
#[test]
fn a_list_that_vanishes_between_the_listing_and_a_read_is_gone() {
    let world = World::new("scan-gone");
    let a = world.tree_unrecorded(&named("a", 1));
    let b = world.tree_unrecorded(&named("b", 1));
    let mut vanish = world.store.vanish_probe.lock().expect("lock");
    vanish.insert(format!("cas/l/{}", a.hex()));
    drop(vanish);
    world
        .store
        .vanish_read
        .lock()
        .expect("lock")
        .insert(format!("cas/l/{}", b.hex()));

    let ran = scan(&world, &["--mode", "apply"]);

    ok(&ran);
    says(
        &ran.out,
        "probed 2, not a list 0, lists 1, all handled true\n",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 0, list gone 2, object lost 0, failed 0\n",
    );
    assert!(!world.holds(&format!("cas/l2/{}", a.hex())));
    assert!(!world.holds(&format!("cas/l2/{}", b.hex())));
}

/// Asserts that a list naming an object the store does not have is counted lost with a problem
/// line, exit 0, and gets no sidecar.
#[test]
fn a_list_naming_a_missing_object_is_lost_and_not_a_failure() {
    let world = World::new("scan-lost");
    let a = world.tree_unrecorded(&named("a", 2));
    world.delete(&a.objects[0]);

    let ran = scan(&world, &["--mode", "apply"]);

    ok(&ran);
    says(
        &ran.out,
        "scan sidecars written 0, would write 0, list gone 0, object lost 1, failed 0\n",
    );
    says(
        &ran.out,
        &format!(
            "  {} lost: the store has no object {}\n",
            a.hex(),
            a.objects[0]
        ),
    );
    assert!(!world.holds(&format!("cas/l2/{}", a.hex())));
}

/// Asserts that a failed read of a candidate's first bytes is a failure of that list, exit 1,
/// and the scan goes on to the others.
#[test]
fn a_failed_read_of_the_first_bytes_fails_that_list_and_the_scan_goes_on() {
    let world = World::new("scan-probe-fails");
    let a = world.tree_unrecorded(&named("a", 1));
    let b = world.tree_unrecorded(&named("b", 1));
    world
        .store
        .fail_read
        .lock()
        .expect("lock")
        .insert(format!("cas/l/{}", a.hex()));

    let ran = scan(&world, &[]);

    assert_eq!(ran.code, 1);
    says(
        &ran.out,
        "probed 2, not a list 0, lists 1, all handled true\n",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 1, list gone 0, object lost 0, failed 1\n",
    );
    says(
        &ran.out,
        &format!(
            "  {} failed: reading the first bytes of cas/l/{}: store answered 500 \
             InternalError: injected\n",
            a.hex(),
            a.hex()
        ),
    );
    assert!(!world.holds(&format!("cas/l2/{}", b.hex())));
}

/// Asserts that a listing that fails ends the scan with status 1, and that the report is still
/// printed and written, with the scan not finished.
#[test]
fn a_failed_listing_ends_the_scan_with_status_1_and_the_report_is_still_written() {
    let world = World::new("scan-list-fails");
    world.tree_unrecorded(&named("a", 1));
    let path = world.path("r.json");
    world
        .store
        .fail_list
        .lock()
        .expect("lock")
        .insert("cas/l/".to_owned());

    let ran = scan(&world, &["--report-json", &path.to_string_lossy()]);

    assert_eq!(ran.code, 1);
    says(
        &ran.err,
        "kbf-l2-backfill: failed: listing cas/l/: store answered 500 InternalError: injected",
    );
    says(
        &ran.out,
        "scan: cas/l keys 0, with sidecar 0, not ids 0, too small 0, too large 0, probed 0, \
         not a list 0, lists 0, all handled false\n",
    );
    let json = std::fs::read_to_string(&path).expect("a report file");
    says(&json, "\"finished\": false");
    says(&json, "\"last_key\": null");

    world.store.fail_list.lock().expect("lock").clear();
    world
        .store
        .fail_list
        .lock()
        .expect("lock")
        .insert("cas/l2/".to_owned());

    let sidecars = scan(&world, &[]);

    assert_eq!(sidecars.code, 1);
    says(
        &sidecars.err,
        "kbf-l2-backfill: failed: listing cas/l2/: store answered 500 InternalError: injected",
    );
    says(&sidecars.out, "lists 0, all handled false\n");
    says(&sidecars.out, "last key none\n");
}

/// Asserts that a bucket with no keys is scanned to its end with nothing counted.
#[test]
fn an_empty_bucket_is_scanned_to_its_end() {
    let world = World::new("scan-empty");

    let ran = scan(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 0, with sidecar 0, not ids 0, too small 0, too large 0, probed 0, \
         not a list 0, lists 0, all handled true\n",
    );
    says(&ran.out, "last key none\n");
    assert_eq!(world.store.pages.load(Ordering::SeqCst), 1);
}

/// Asserts that both prefixes are read in pages of 1000 that do not line up: 1700 lists in key
/// order against 1100 sidecars, every third id, and each id counted once.
#[test]
fn pages_of_both_prefixes_that_do_not_line_up_are_joined_by_id() {
    let world = World::new("scan-pages");
    for at in 0..1700_u64 {
        world.put(&format!("cas/l/{}", id(2 * at)), b"tiny");
    }
    for at in 0..1100_u64 {
        world.put(&format!("cas/l2/{}", id(3 * at)), b"s");
    }

    let ran = scan(&world, &[]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 1700, with sidecar 550, not ids 0, too small 1150, too large 0, \
         probed 0, not a list 0, lists 0, all handled true\n",
    );
    says(&ran.out, &format!("last key {}\n", id(2 * 1699)));
    assert_eq!(world.store.pages.load(Ordering::SeqCst), 4);
}

/// Asserts that `--start-after` resumes the scan after an id: the keys and sidecars up to it
/// are not looked at.
#[test]
fn start_after_resumes_the_scan_after_an_id() {
    let world = World::new("scan-resume");
    for at in 1..=5_u64 {
        world.put(&format!("cas/l/{}", id(at)), b"tiny");
    }
    world.put(&format!("cas/l2/{}", id(2)), b"s");
    world.put(&format!("cas/l2/{}", id(4)), b"s");

    let ran = scan(&world, &["--start-after", &id(3)]);

    ok(&ran);
    says(
        &ran.out,
        "scan: cas/l keys 2, with sidecar 1, not ids 0, too small 1, too large 0, probed 0, \
         not a list 0, lists 0, all handled true\n",
    );
    says(&ran.out, &format!("last key {}\n", id(5)));
}

/// Asserts that `--limit-trees` stops the scan after that many lists handled, not finished,
/// with the id of the last list as `last_key`, and that `--start-after` it goes on to the rest.
#[test]
fn limit_trees_stops_the_scan_and_start_after_goes_on() {
    let world = World::new("scan-limit");
    let trees = [
        world.tree_unrecorded(&named("a", 1)),
        world.tree_unrecorded(&named("b", 1)),
        world.tree_unrecorded(&named("c", 1)),
    ];
    let mut ids: Vec<String> = trees.iter().map(|tree| tree.hex()).collect();
    ids.sort();

    let first = scan(&world, &["--limit-trees", "2"]);

    ok(&first);
    says(&first.out, "lists 2, all handled false\n");
    says(
        &first.out,
        "scan sidecars written 0, would write 2, list gone 0, object lost 0, failed 0\n",
    );
    says(&first.out, &format!("last key {}\n", ids[1]));

    let rest = scan(&world, &["--start-after", &ids[1]]);

    ok(&rest);
    says(&rest.out, "lists 1, all handled true\n");
    says(&rest.out, "would write 1, list gone 0");
}

/// Asserts that the pass over the unlisted trees runs first, so a tree it writes has its sidecar
/// when the scan lists the bucket and is not handled again.
#[test]
fn the_unlisted_pass_runs_before_the_scan_and_its_trees_are_not_handled_twice() {
    let world = World::new("scan-after-unlisted");
    let tree = world.tree(&named("u", 1));

    let ran = scan(&world, &["--mode", "apply"]);

    ok(&ran);
    says(
        &ran.out,
        "backfill: unlisted within 14 days, trees 1, all handled true\n",
    );
    says(
        &ran.out,
        "sidecars written 1, would write 0, list gone 0, object lost 0, failed 0\n",
    );
    says(
        &ran.out,
        "scan sidecars written 0, would write 0, list gone 0, object lost 0, failed 0\n",
    );
    says(&ran.out, "with sidecar 1, not ids 0, too small 1");
    assert!(world.unlisted().is_empty());
    assert!(world.holds(&format!("cas/l2/{}", tree.hex())));
}

/// Asserts that a failure of the unlisted pass ends the run before the scan, and that the
/// report has no scan.
#[test]
fn a_failed_unlisted_pass_ends_the_run_before_the_scan() {
    let world = World::new("scan-unlisted-fails");
    world.tree_unrecorded(&named("a", 1));
    world.index.fail_unlisted.store(true, Ordering::SeqCst);

    let ran = scan(&world, &[]);

    assert_eq!(ran.code, 1);
    assert!(!ran.out.contains("scan"), "{}", ran.out);
    assert_eq!(world.store.pages.load(Ordering::SeqCst), 0);
}

/// Asserts that the probes are spaced by `--trees-per-second`, and in an apply each list handled
/// is too.
#[test]
fn the_probes_and_the_lists_handled_are_paced() {
    let world = World::new("scan-pace-dry");
    for tag in ["a", "b", "c"] {
        world.tree_unrecorded(&named(tag, 1));
    }

    ok(&scan(&world, &["--trees-per-second", "10"]));

    assert_eq!(world.naps.waits(), vec![Duration::from_millis(100); 2]);

    let applied = World::new("scan-pace-apply");
    for tag in ["a", "b", "c"] {
        applied.tree_unrecorded(&named(tag, 1));
    }

    ok(&scan(
        &applied,
        &["--mode", "apply", "--trees-per-second", "10"],
    ));

    assert_eq!(applied.naps.waits(), vec![Duration::from_millis(100); 5]);
}

/// Asserts that a list recorded unlisted whose bytes are not a list stays a failure of the
/// unlisted pass, exit 1: only the scan counts such an object as not a list.
#[test]
fn an_unlisted_row_whose_bytes_are_not_a_list_is_still_a_failure() {
    let world = World::new("scan-unlisted-junk");
    let junk = junk();
    world.put(&format!("cas/l/{}", sha_hex(&junk)), &junk);
    let tree: [u8; 32] = Sha256::digest(&junk).into();
    world.index.record_unlisted(&tree).expect("record");

    let ran = world.run(&["--mode", "apply"]);

    assert_eq!(ran.code, 1);
    says(&ran.out, "object lost 0, failed 1\n");
    says(&ran.out, "not a tree list");
    assert!(!ran.out.contains("scan"), "{}", ran.out);
}

/// Asserts the report file of a scan, byte for byte, and that a run without `--scope all-lists`
/// has no scan in its report.
#[test]
fn the_report_json_has_the_scan_beside_the_backfill_only_when_the_scan_ran() {
    let world = World::new("scan-golden");
    let tree = world.tree_unrecorded(&named("a", 1));
    let path = world.path("r.json");
    let last = tree.hex().max(sha_hex(&named("a", 1)[0]));

    ok(&scan(&world, &["--report-json", &path.to_string_lossy()]));

    let expected = format!(
        r#"{{
  "mode": "dry-run",
  "backfill": {{
    "within_days": 14,
    "trees_seen": 0,
    "written": 0,
    "would_write": 0,
    "gone": 0,
    "lost": 0,
    "failed": 0,
    "objects_read": 0,
    "bytes_read": 0,
    "finished": true,
    "problems": []
  }},
  "scan": {{
    "keys_listed": 2,
    "keys_not_ids": 0,
    "with_sidecar": 0,
    "too_small": 1,
    "too_large": 0,
    "probed": 1,
    "not_a_list": 0,
    "lists_seen": 1,
    "would_write": 1,
    "written": 0,
    "gone": 0,
    "lost": 0,
    "failed": 0,
    "objects_read": 0,
    "bytes_read": 0,
    "last_key": "{last}",
    "finished": true,
    "problems": []
  }},
  "audit": null
}}"#
    );
    assert_eq!(std::fs::read_to_string(&path).expect("a report"), expected);

    let plain = world.path("plain.json");
    let ran = world.run(&["--report-json", &plain.to_string_lossy()]);

    ok(&ran);
    assert!(!ran.out.contains("scan"), "{}", ran.out);
    let text = std::fs::read_to_string(&plain).expect("a report");
    assert!(!text.contains("scan"), "{text}");
}
