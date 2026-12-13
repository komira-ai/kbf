//! The pack of a Mac job: the Mac's agent commits it to the tier store only after the job ended
//! and its processes are swept, so the frontend reads it again while the store has none, for a
//! Mac job and only for one.

use std::time::Duration;

use js_proto::v1::{ExecMode, Shape};
use kbf_front::{Dispatch as _, Finished};
use kbf_job_client::fake::Machine;
use tonic::Code;

use super::*;
use crate::executor::mac::{PACK_LATE, PACK_WAIT};
use crate::executor::tests::{Caller, IMAGE, ONE_ATTEMPT_ASKED, Rig, Setup};
use crate::executor::{ActionFacts, MacOptions, MacPool, RejectReason, System};
use crate::test_log::capture;

/// The text of the WARN line of a Mac pack still absent [`PACK_LATE`] after its job ended.
const LATE_LINE: &str =
    "the Mac job ended well, and its tier store still has no pack under its key";

/// The counter of Mac packs still absent [`PACK_LATE`] after their job ended.
const LATE_COUNTED: &str = "kbf_executor_mac_packs_late_total ";

/// The lines of `text` holding [`LATE_LINE`].
fn late_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.contains(LATE_LINE))
        .collect()
}

/// The macOS `kbf-task` bundle of a release, by its manifest digest.
const BUNDLE: &str =
    "kbf-task@sha256:9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a";

/// A rig whose executor has Macs and whose job service has one, `mac-1`, as a Mac's agent reports
/// itself (`os=macos`, `arch=arm64`, the native runtime) with no Xcode; its actions ask for a Mac
/// when `mac`. The Mac job, which names no `exec` and no Xcode, is placed on it.
async fn rig(mac: bool) -> Rig {
    rig_over(mac, Setup::default()).await
}

/// [`rig`], built with `setup`.
async fn rig_over(mac: bool, setup: Setup) -> Rig {
    let rig = Rig::build(setup, |cfg| {
        cfg.mac = Some(MacPool {
            bundle: BUNDLE.to_owned(),
            os_version: crate::executor::DEFAULT_MAC_OS_VERSION,
            roots: None,
        });
    })
    .await;
    rig.fake.add_host(
        "mac-1",
        Machine {
            shape: Shape {
                cpu_millis: 16_000,
                memory_bytes: 64 << 30,
                gpus: 0,
                gpu_class: String::new(),
                disk_bytes: Some(1 << 40),
            },
            os: "macos".to_owned(),
            arch: "arm64".to_owned(),
            exec: ExecMode::SandboxExec,
            xcodes: Vec::new(),
        },
    );
    if mac {
        let mut facts = rig.inputs.facts.lock().expect("facts");
        let shape = crate::action_usage::Shape::of(&["cc".to_owned()], &["o".to_owned()]);
        *facts = Ok(ActionFacts {
            image: IMAGE.to_owned(),
            timeout: Some(Duration::from_secs(60)),
            system: System::Macos {
                os_version: None,
                options: MacOptions::default(),
            },
            arch: None,
            vm: None,
            fuse_device: false,
            size_class: crate::executor::size_class::SizeClass::of_action(&shape),
        });
    }
    rig
}

/// The ingest answers `n` reads with no object under the key, then a clean run.
fn absent_for(rig: &Rig, n: usize) {
    let mut script = rig.ingest.script.lock().expect("script");
    script.extend((0..n).map(|_| Ingested::Reject(RejectReason::Missing)));
}

/// The keys of the packs read, in order.
fn keys_read(rig: &Rig) -> Vec<String> {
    let read = rig.ingest.ingested.lock().expect("reads");
    read.iter().map(|(_, key)| key.clone()).collect()
}

/// The host `host` runs attempt `attempt` of `caller`'s operation to an exit of 0.
async fn ends_well(rig: &Rig, caller: &Caller, attempt: u32, host: &str) {
    let job = rig.submitted(caller, attempt).await;
    assert!(rig.fake.place(&job, host), "{job} is placed on {host}");
    assert!(rig.fake.starting(&job) && rig.fake.run(&job), "{job} runs");
    assert!(rig.fake.finish(&job, 0), "{job} finishes");
}

/// Asserts that a Mac job that ended well, whose pack the store does not have yet, has the same
/// key read again every poll until the store has it, and that the caller is answered from that
/// read with no second job. Catches a Mac run failed as the farm's (and the action run again)
/// because its pack was read before its Mac's tier store stored it.
#[tokio::test(start_paused = true)]
async fn a_mac_jobs_pack_is_read_again_until_the_store_has_it() {
    let rig = rig(true).await;
    absent_for(&rig, 2);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    let finished = rig.until_done(&caller).await;
    assert!(
        matches!(&finished, Finished::Ran(result) if result.exit_code == 0),
        "{finished:?}"
    );
    let keys = keys_read(&rig);
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    assert_eq!(rig.fake.jobs().len(), 1);
}

/// Asserts that a Mac job whose pack is still absent [`PACK_LATE`] after the frontend saw it end
/// is written at WARN once, naming the run, the key, the job and its host, and counted once: no
/// line and no count at the read a poll before, one at the read [`PACK_LATE`] after, and no
/// second over the reads of the next minutes; the wait goes on, and the caller is answered from
/// the pack once the store has it, with no second job. Catches a wait of up to [`PACK_WAIT`]
/// that says nothing until it gives up.
#[tokio::test(start_paused = true)]
async fn a_mac_pack_still_absent_a_minute_after_its_job_ended_is_warned_of_once() {
    let rig = rig(true).await;
    let log = capture();
    absent_for(&rig, 100_000);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    rig.until("the first read", || keys_read(&rig).len() == 1)
        .await;
    rig.advance(PACK_LATE - rig.cfg.poll).await;
    assert_eq!(keys_read(&rig).len(), 2, "one read a poll before");
    assert!(late_lines(&log.text()).is_empty(), "{}", log.text());
    assert_eq!(rig.counted(LATE_COUNTED), 0);

    rig.advance(rig.cfg.poll).await;
    assert_eq!(keys_read(&rig).len(), 3, "one read at the bound");
    let text = log.text();
    let lines = late_lines(&text);
    assert_eq!(lines.len(), 1, "{text}");
    let key = &keys_read(&rig)[0];
    let job = &rig.fake.jobs()[0].id;
    for field in [
        "WARN".to_owned(),
        "run=".to_owned(),
        format!("key={key}"),
        format!("job={job}"),
        "host=mac-1".to_owned(),
        "waited_secs=60".to_owned(),
    ] {
        assert!(lines[0].contains(&field), "{field} in {}", lines[0]);
    }
    assert_eq!(rig.counted(LATE_COUNTED), 1);

    for _ in 0..(4 * 60) {
        rig.advance(Duration::from_secs(1)).await;
    }
    assert!(keys_read(&rig).len() >= 3 + 4 * 60, "read again every poll");
    assert_eq!(late_lines(&log.text()).len(), 1, "{}", log.text());
    assert_eq!(rig.counted(LATE_COUNTED), 1);

    rig.ingest.script.lock().expect("script").clear();
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    assert_eq!(rig.fake.jobs().len(), 1);
    assert_eq!(rig.counted(LATE_COUNTED), 1);
}

/// Asserts that a Mac job whose pack the store has before [`PACK_LATE`] has passed is not warned
/// of or counted, even after the bound: the caller is answered from the pack, and the minutes
/// after it read nothing more. Catches a warning of a wait that had already ended well.
#[tokio::test(start_paused = true)]
async fn a_mac_pack_stored_within_a_minute_is_not_warned_of() {
    let rig = rig(true).await;
    let log = capture();
    absent_for(&rig, 2);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let reads = keys_read(&rig).len();
    assert_eq!(reads, 3);
    rig.advance(PACK_LATE * 2).await;
    assert_eq!(keys_read(&rig).len(), reads, "no read after the pack");
    assert!(late_lines(&log.text()).is_empty(), "{}", log.text());
    assert_eq!(rig.counted(LATE_COUNTED), 0);
}

/// Asserts that a Mac job whose pack is still absent once [`PACK_WAIT`] has passed is the farm's
/// failure: the action runs again as the next attempt, under a new key, and its caller is
/// answered from that attempt. Catches a wait that never ends, holding the operation for a pack
/// its Mac never stores. The action's timeout is the executor's longest, so its deadline leaves
/// room for the rerun after [`PACK_WAIT`].
#[tokio::test(start_paused = true)]
async fn a_mac_jobs_pack_still_absent_after_the_wait_runs_the_action_again() {
    let rig = rig(true).await;
    if let Ok(facts) = rig.inputs.facts.lock().expect("facts").as_mut() {
        facts.timeout = Some(rig.cfg.max_run);
    }
    absent_for(&rig, 2);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    rig.until("the first read", || keys_read(&rig).len() == 1)
        .await;
    rig.advance(PACK_WAIT).await;
    rig.until("the read after the wait", || keys_read(&rig).len() == 2)
        .await;
    ends_well(&rig, &caller, 1, "mac-1").await;
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let keys = keys_read(&rig);
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert_eq!(keys[0], keys[1]);
    assert_ne!(
        keys[2], keys[0],
        "the next attempt has its own put directory"
    );
    assert_eq!(rig.fake.jobs().len(), 2);
    assert_eq!(
        rig.counted("kbf_executor_runs_total{outcome=\"infra\"} "),
        1
    );
}

/// Asserts that a Linux job whose pack is absent is not waited on: the key is read once and the
/// action runs again as the next attempt. Catches the Mac wait applied to a Linux job, whose
/// store holds the pack before the job can end.
#[tokio::test(start_paused = true)]
async fn a_linux_jobs_absent_pack_is_read_once() {
    let rig = rig(false).await;
    absent_for(&rig, 1);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "h1").await;
    ends_well(&rig, &caller, 1, "h1").await;
    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let keys = keys_read(&rig);
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_ne!(keys[0], keys[1]);
    rig.advance(PACK_LATE * 2).await;
    assert_eq!(
        rig.counted(LATE_COUNTED),
        0,
        "a Linux pack is not waited on"
    );
}

/// Asserts that a cancel while the frontend waits for a Mac job's pack answers the caller
/// CANCELLED and stops the reads, and sends the job service no cancel: the job has ended.
/// Catches a caller that cancels and is held until the wait ends.
#[tokio::test(start_paused = true)]
async fn a_cancel_while_a_mac_pack_is_awaited_answers_cancelled() {
    let rig = rig(true).await;
    absent_for(&rig, 1_000);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    rig.until("the first read", || !keys_read(&rig).is_empty())
        .await;
    assert!(rig.exec.cancel(&caller.name));
    let finished = rig.until_done(&caller).await;
    let Finished::Failed(status) = finished else {
        panic!("not cancelled: {finished:?}");
    };
    assert_eq!(status.code, Code::Cancelled as i32);
    let reads = keys_read(&rig).len();
    rig.advance(rig.cfg.poll * 4).await;
    assert_eq!(keys_read(&rig).len(), reads, "no read after the cancel");
    assert_eq!(rig.calls_of("CancelJob"), 0);
    assert_eq!(rig.fake.jobs().len(), 1);
}

/// Asserts that a Mac operation's row names the tree list its job's tree is mounted from (the
/// ref of tierstore's provider in the Mac job's mount), as `cas/l/<id>`, while the job runs.
/// Catches: a Mac job, always in the list form, whose open operation names no list, so the
/// collector of tree lists would take its list for one no job needs.
#[tokio::test(start_paused = true)]
async fn a_mac_operations_row_names_its_jobs_tree_list() {
    let stored = Setup {
        store: true,
        record: false,
    };
    let rig = rig_over(true, stored).await;
    let key = format!("cas/l/{}", "cd".repeat(32));
    *rig.inputs.tree.lock().expect("tree") = Ok(key.clone());
    let caller = rig.submit(1);
    let job = rig.submitted(&caller, 0).await;
    let spec = rig.fake.submitted(&job).expect("submitted");
    assert!(crate::executor::mac::is_mac(Some(&spec)), "a Mac job");
    let row = rig.rows("reader").op(caller.operation()).expect("a read");
    assert_eq!(row.expect("open").tree, Some(key));
}

/// Catches a Mac job's result thrown away because its callers left while its pack was awaited:
/// the grace for an operation with no caller runs out twice over during the wait and cancels
/// nothing, and once the store has the pack the operation is answered from it.
#[tokio::test(start_paused = true)]
async fn a_mac_jobs_pack_awaited_with_no_caller_is_not_cancelled() {
    let mut rig = rig(true).await;
    rig.cfg.no_caller_grace = Duration::from_secs(30);
    rig.exec = rig.executor(&rig.cfg.instance.clone());
    absent_for(&rig, 1000);
    let caller = rig.submit(1);
    ends_well(&rig, &caller, 0, "mac-1").await;
    rig.until("the first read", || keys_read(&rig).len() == 1)
        .await;
    let name = caller.name.clone();
    drop(caller);
    crate::executor::tests::settle().await;
    for _ in 0..4 {
        rig.advance(Duration::from_secs(20)).await;
    }
    assert_eq!(
        rig.counted("kbf_executor_operations_cancelled_no_caller_total "),
        0
    );
    assert_eq!(rig.exec.open(), 1, "the operation was ended");
    rig.ingest.script.lock().expect("script").clear();
    let kept = Caller::of(rig.exec.wait(&name).expect("open"));
    let finished = rig.until_done(&kept).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    assert_eq!(rig.fake.jobs().len(), 1);
}

/// Asserts that a Mac operation's jobs, the first and kbf's rerun of it after its Mac was lost,
/// each ask the job service for one attempt. Catches a Mac job that leaves the service to place
/// it again under its own id, into the put directory it wrote.
#[tokio::test(start_paused = true)]
async fn every_mac_job_asks_the_service_for_one_attempt() {
    let rig = rig(true).await;
    let caller = rig.submit(1);
    let lost = rig.submitted(&caller, 0).await;
    assert!(rig.fake.place(&lost, "mac-1"), "{lost} is placed");
    assert!(
        rig.fake.starting(&lost) && rig.fake.run(&lost),
        "{lost} runs"
    );
    assert!(rig.fake.lose(&lost));
    ends_well(&rig, &caller, 1, "mac-1").await;

    let finished = rig.until_done(&caller).await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    let jobs = rig.fake.jobs();
    assert_eq!(jobs.len(), 2);
    for job in &jobs {
        let spec = job.spec.as_ref().expect("the job's spec");
        assert!(
            crate::executor::mac::is_mac(Some(spec)),
            "{} is a Mac job",
            job.id
        );
        assert_eq!(spec.retry, ONE_ATTEMPT_ASKED, "{}", job.id);
    }
}
