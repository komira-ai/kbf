//! The cases run by the driver against the `kbf` of this build: the binary cargo builds in the
//! profile's directory (`target/<profile>/kbf`, from `kbf-cli`, which a workspace test run
//! builds), over a database server of the test run (`KBF_TEST_POSTGRES_URL`, as every test
//! that needs Postgres has it). The large-object cases run once over the stand-in for SeaweedFS's
//! `weed server` (this crate's `kbf-blackbox-weed-stand-in`, packed as SeaweedFS's release
//! archive is) and once over the S3 service of the driver's own process.
//!
//! Each test asserts the driver's exit 0 and the `PASS` line of each of its cases; the driver's
//! report is the failure message otherwise. On the farm the same cases run against a released
//! package (BUCK, `blackbox_test`).

use std::path::{Path, PathBuf};

use kbf_blackbox::driver::drive;
use kbf_testkit::dir::TestDir;

/// The `kbf` of this build: `target/<profile>/kbf`, the nearest `kbf` file in a directory above
/// this test binary (which is `target/<profile>/deps/cases-<hash>` in one cargo layout and
/// deeper under `target/<profile>/build/` in another).
fn kbf() -> PathBuf {
    let exe = std::env::current_exe().expect("the test binary");
    let name = format!("kbf{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .skip(1)
        .map(|dir| dir.join(&name))
        .find(|kbf| kbf.is_file());
    found.unwrap_or_else(|| {
        panic!(
            "no kbf in a directory above {}: build it first (`cargo build -p kbf-cli --bin kbf`; \
             a workspace test run builds it)",
            exe.display()
        )
    })
}

/// Writes SeaweedFS's release archive as the driver is given it, its `weed` the stand-in.
fn stand_in_archive(path: &Path) {
    let weed =
        std::fs::read(env!("CARGO_BIN_EXE_kbf-blackbox-weed-stand-in")).expect("the stand-in");
    let file = std::fs::File::create(path).expect("created");
    let gzip = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(weed.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, "weed", weed.as_slice())
        .expect("appended");
    tar.into_inner()
        .expect("the tar")
        .finish()
        .expect("the gzip");
}

/// Runs `cases` with the driver, from a directory holding SeaweedFS's archive when `seaweed`;
/// asserts each passed.
fn passes(name: &str, cases: &[&str], seaweed: bool) {
    let kbf = kbf();
    let database = kbf_state::postgres::TestDatabase::empty();
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), &format!("kbf-blackbox-{name}"));
    let beside = dir.path().join("beside");
    std::fs::create_dir_all(&beside).expect("made");
    if seaweed {
        stand_in_archive(&beside.join("seaweedfs.tar.gz"));
    }
    let mut args = vec![
        "kbf-blackbox".to_owned(),
        format!("--kbf={}", kbf.display()),
        format!("--postgres-url={}", database.url()),
        format!("--scratch={}", dir.path().join("scratch").display()),
    ];
    args.extend(cases.iter().map(|c| format!("--case={c}")));
    let mut out = Vec::new();
    let code = drive(&args, &beside, &mut out);
    let said = String::from_utf8_lossy(&out);
    assert_eq!(code, 0, "{said}");
    for case in cases {
        assert!(said.contains(&format!("\nPASS {case}\n")), "{case}: {said}");
    }
}

/// K1: the start rides out a store that is busy, failing and cut off, and gives up with exit 1
/// on one that stays down.
#[test]
fn the_start_rides_out_store_faults_and_gives_up_on_a_store_that_stays_down() {
    passes("start", &["start-store-faults", "start-store-down"], false);
}

/// K2: the base tree's publish holds exactly 16 calls in flight and writes the root last.
#[test]
fn the_base_tree_is_published_sixteen_objects_at_a_time_the_root_last() {
    passes("publish", &["base-publish-in-flight"], false);
}

/// K3: FindMissingBlobs agrees with what Execute finds when packs cannot be read.
#[test]
fn find_missing_blobs_agrees_with_execute_when_packs_cannot_be_read() {
    passes(
        "presence",
        &[
            "presence-not-found",
            "presence-empty-read",
            "presence-refused",
            "presence-transient",
        ],
        false,
    );
}

/// K4: a stopped frontend writes every answer it owes, and a cut drain answers UNAVAILABLE.
#[test]
fn a_stopped_frontend_writes_what_it_owes_and_a_cut_drain_answers_unavailable() {
    passes(
        "drain",
        &["drain-owed-answers", "drain-bound", "drain-second-sigterm"],
        false,
    );
}

/// K5 over the stand-in for SeaweedFS: a put cut at the store leaves no object of the wrong
/// length.
#[test]
fn a_large_put_cut_at_the_store_leaves_no_short_object_in_seaweedfs() {
    passes("large-seaweed", &["large-put-cut-store"], true);
}

/// K5 over the driver's own S3 service: a put whose client stops leaves no short object.
#[test]
fn a_large_put_whose_client_stops_leaves_no_short_object() {
    passes("large-fake", &["large-put-cut-client"], false);
}
