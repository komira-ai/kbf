//! What a submitted job holds: its network, labels, constraints, needs and the task tool's
//! flags, and what the executor refuses to submit at all.

use std::time::Duration;

use js_proto::v1::{ExecMode, NetworkLevel, Shape};
use kbf_front::{ActionLabel, Finished};
use kbf_job_client::fake::{Fault, Machine};
use kbf_server::executor::{ActionFacts, MintError, SizeClass, System, TASK_IN_TREE};
use tonic::Code;

use crate::rig::{Caller, HOST, IMAGE, Posted, Rig, locked, machine, submits};

fn code(finished: &Finished) -> Code {
    match finished {
        Finished::Failed(status) => Code::from_i32(status.code),
        other => panic!("not a failure: {other:?}"),
    }
}

fn message(finished: &Finished) -> String {
    match finished {
        Finished::Failed(status) => status.message.clone(),
        other => panic!("not a failure: {other:?}"),
    }
}

/// The first job of the action of tag 3, and the caller it was submitted for.
async fn submitted(rig: &Rig) -> (Caller, Posted) {
    let caller = rig.submit(3);
    let job = rig.first_job(3).await;
    (caller, job)
}

/// A host of the default machine that reports `disk` bytes of scratch disk (`None`: reports no
/// disk at all).
fn host_with_disk(disk: Option<u64>) -> Machine {
    let base = machine(64, "x86_64");
    Machine {
        shape: Shape {
            disk_bytes: disk,
            ..base.shape.clone()
        },
        ..base
    }
}

/// Catches a submitted job that gives the action more than it should or leaks what it must
/// not: no image, no port, no environment, no file, the task tool in the tree as the job's
/// command, no network, the labels, which every list of jobs shows, hold the frontend, the
/// process, the size class, the kind and the time limit and nothing else, no argument carries a url, a grant or a
/// secret, and the flags of the removed presigned task (`--pack-url`, `--grant-token`,
/// `--insecure-argv-secrets`, `--allow-plain-http-put`, `--allow-plain-http-grant`,
/// `--locate`, `--work-dir`) and the retired `--root-der` are absent.
#[tokio::test]
async fn a_job_holds_no_image_port_file_network_or_secret() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    let (_caller, job) = submitted(&rig).await;
    let spec = &job.spec;
    assert!(spec.image.is_empty());
    assert!(spec.ports.is_empty() && spec.host_ports.is_empty());
    assert!(spec.env.is_empty());
    assert_eq!(spec.command, TASK_IN_TREE);
    assert!(spec.files.is_empty());
    assert_eq!(spec.network(), NetworkLevel::None);
    let labels = &spec.labels;
    assert_eq!(labels.len(), 5, "{labels:?}");
    assert_eq!(
        labels.get("kbf-time-limit").map(String::as_str),
        Some("action-60000")
    );
    assert_eq!(
        labels.get("size-class").map(String::as_str),
        Some("root.pkg.t.cc.build")
    );
    assert_eq!(
        labels.get("size-fallback").map(String::as_str),
        Some("cc.build.kind")
    );
    assert_eq!(
        labels.get("kbf-frontend").map(String::as_str),
        Some("front-1")
    );
    assert_eq!(
        labels.get("kbf-instance").map(String::as_str),
        Some(rig.cfg.instance.as_str())
    );
    for arg in &spec.args {
        assert!(!arg.contains("://"), "a url is in {arg:?}");
    }
    for flag in [
        "--pack-url",
        "--grant-token",
        "--grant-url",
        "--insecure-argv-secrets",
        "--allow-plain-http-put",
        "--allow-plain-http-grant",
        "--locate",
        "--root-der",
        "--work-dir",
    ] {
        assert!(!spec.args.iter().any(|a| a == flag), "{flag} was passed");
    }
}

/// Asserts that a job whose Execute's client sent no target or action kind (as Buck2 sends
/// none) is sent the history key its action's own paths give, `<target> <kind words> <output
/// path>` as they are, less a Rust unit's cargo unit hash
/// (`root//pkg:t cc o`: never lowered, cut or hashed as the `size-class` label is), and that
/// one whose client sent both is sent `<target_id> <action_mnemonic>` as sent, from the
/// Execute through the executor to the submitted job. Catches the client's metadata dropped
/// before the job is made, a job sent no key, and a key written as a label value.
#[tokio::test]
async fn a_job_is_sent_its_history_key_from_the_client_else_from_its_paths() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    let (_caller, job) = submitted(&rig).await;
    assert_eq!(job.spec.history_key, "root//pkg:t cc o");
    assert_eq!(
        job.spec.labels.get("size-class").map(String::as_str),
        Some("root.pkg.t.cc.build")
    );
    let sent = ActionLabel {
        mnemonic: Some("CppCompile".to_owned()),
        target: Some("//app/Server:server".to_owned()),
    };
    rig.submit_sent(4, sent);
    let job = rig.first_job(4).await;
    assert_eq!(job.spec.history_key, "//app/Server:server CppCompile");
}

/// The facts of a Mojo compile of `komira//src/sdk_exec:sdk_exec` writing `out` under the target.
fn sdk_exec_compile(out: &str) -> ActionFacts {
    let path = format!("buck-out/v2/art/komira/7a3c1e9f0b2d4c68/src/sdk_exec/__sdk_exec__/{out}");
    let words = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    let shape = kbf_server::action_usage::Shape::of(
        &words(&["mojo_compile", "a.mojo", "-o", &path]),
        &words(&[&path]),
    );
    ActionFacts {
        image: IMAGE.to_owned(),
        timeout: Some(Duration::from_secs(60)),
        system: System::Linux,
        arch: None,
        vm: None,
        fuse_device: false,
        size_class: SizeClass::of_action(&shape),
    }
}

/// Asserts that the jobs of two coverage compiles of one target, one of them new, are sent one
/// `size-class` label, the target, the kind and the outputs' first directory
/// (`komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build`), which the job service keeps their
/// runs under as each job's target class, each its own history key, and the kind as their
/// `size-fallback`. Catches a new coverage compile whose jobs name no class its siblings teach,
/// so that with no history of its own the only history it has is its kind's.
#[tokio::test]
async fn a_new_compile_is_sent_the_class_of_its_targets_compiles_under_its_first_directory() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    let mut jobs = Vec::new();
    for (tag, out) in [
        (3, "cov/tests/test_run_sql_cte/test_run_sql_cte"),
        (5, "cov/tests/test_run_plan_control/test_run_plan_control"),
    ] {
        *locked(&rig.inputs.facts) = Ok(sdk_exec_compile(out));
        let _caller = rig.submit(tag);
        jobs.push(rig.first_job(tag).await);
    }
    for (job, out) in jobs.iter().zip([
        "cov/tests/test_run_sql_cte/test_run_sql_cte",
        "cov/tests/test_run_plan_control/test_run_plan_control",
    ]) {
        let labels = &job.spec.labels;
        assert_eq!(
            labels.get("size-class").map(String::as_str),
            Some("komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build")
        );
        assert_eq!(
            labels.get("size-fallback").map(String::as_str),
            Some("mojo_compile.build.kind")
        );
        assert_eq!(
            job.spec.history_key,
            format!("komira//src/sdk_exec:sdk_exec mojo_compile {out}")
        );
    }
}

/// Catches a job the preparation refuses (an input not held, a tree over budget) being run
/// again as if the farm were at fault: asking again gives the same answer, so it is the
/// caller's to fix and ends as an invalid argument at the first attempt, and nothing is
/// submitted.
#[tokio::test]
async fn a_job_the_preparation_refuses_is_the_callers_not_run_again() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    rig.ingest
        .mint_fails
        .lock()
        .expect("mint")
        .push_back(MintError::Refused("an input is not held".to_owned()));
    let mut caller = rig.submit(3);
    let finished = caller.done().await;
    assert_eq!(code(&finished), Code::InvalidArgument, "{finished:?}");
    assert!(
        message(&finished).contains("an input is not held"),
        "{finished:?}"
    );
    assert!(rig.jobs().is_empty(), "submitted without a directory");
    assert!(submits(&rig.fake.calls()).is_empty());
    assert_eq!(
        rig.ingest.minted.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// Catches a directory the mint would not issue being submitted anyway: the job needs a put
/// directory to commit into, and without one it is infrastructure, so nothing is submitted for
/// that attempt and the operation runs again as its next attempt, which the mint then answers.
#[tokio::test]
async fn a_put_directory_that_cannot_be_issued_is_run_again_not_submitted() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    rig.ingest
        .mint_fails
        .lock()
        .expect("mint")
        .push_back(MintError::Unavailable("no secret".to_owned()));
    let mut caller = rig.submit(3);
    let job = rig.first_job(3).await;
    assert!(
        job.id().ends_with("-1"),
        "the first attempt made no job: {}",
        job.id()
    );
    rig.host_finishes(job.id(), HOST, 0);
    let finished = caller.done().await;
    assert!(matches!(finished, Finished::Ran(_)), "{finished:?}");
    assert_eq!(rig.jobs().len(), 1);
}

/// Catches a job that asks for any host: its constraints name Linux, the architecture the
/// config reports and containers, so the job service never places it on a host of another
/// kind.
#[tokio::test]
async fn a_job_asks_for_linux_the_configured_architecture_and_containers() {
    for arch in ["x86_64", "arm64"] {
        let rig = Rig::start(&[], move |cfg| cfg.arch = arch.to_owned()).await;
        rig.fake.add_host(HOST, machine(64, arch));
        let (_caller, job) = submitted(&rig).await;
        let wants = job.spec.constraints.as_ref().expect("constraints");
        assert_eq!(wants.os, "linux");
        assert_eq!(wants.arch, arch);
        assert_eq!(wants.exec(), ExecMode::Container);
    }
}

/// Catches a job of this executor reaching a host of another kind, or a refusal of that being
/// run again for ever: a job service whose only host is of another architecture or system
/// refuses the submit `no-capable-host`, which nothing could ever satisfy, so the action ends
/// INVALID_ARGUMENT after one submit and no further attempt.
#[tokio::test]
async fn only_hosts_of_the_reported_system_and_architecture_take_the_job() {
    let other_system = Machine {
        os: "macos".to_owned(),
        ..machine(64, "x86_64")
    };
    for other in [machine(64, "aarch64"), other_system] {
        let rig = Rig::start(&[], |_| {}).await;
        rig.fake.add_host("other", other);
        let mut caller = rig.submit(3);
        let finished = caller.done().await;
        assert_eq!(code(&finished), Code::InvalidArgument, "{finished:?}");
        assert!(
            message(&finished).contains("no-capable-host"),
            "{finished:?}"
        );
        assert!(rig.jobs().is_empty());
        assert_eq!(
            submits(&rig.fake.calls()).len(),
            1,
            "the action was tried again"
        );
    }
}

/// Catches a job that asks the job service for disk: a job does not carry `disk_bytes` (unset,
/// not zero, so the service has no disk to place it by), whatever the host reports. It names no
/// CPU and no memory either (the service sizes it from its class), and is not the whole host.
#[tokio::test]
async fn no_job_books_disk() {
    let rig = Rig::start(&[HOST], |_| {}).await;
    let (_caller, shared) = submitted(&rig).await;
    let needs = shared.spec.needs.as_ref().expect("needs");
    assert_eq!(needs.disk_bytes, None, "{needs:?}");
    assert_eq!((needs.cpu_millis, needs.memory_bytes), (0, 0), "{needs:?}");
    assert!(!needs.whole_host, "{needs:?}");
}

/// Catches a job placed only on a host that reports scratch disk: a host that reports none, and
/// one that reports zero bytes, each take the job: the job service makes it (it is never
/// refused `no-capable-host`, which would end the action), after one submit and no second.
#[tokio::test]
async fn a_job_is_placed_on_a_host_that_reports_no_disk() {
    for disk in [None, Some(0)] {
        let rig = Rig::start(&[], |_| {}).await;
        rig.fake.add_host(HOST, host_with_disk(disk));
        let (_caller, job) = submitted(&rig).await;
        assert_eq!(job.spec.needs.as_ref().and_then(|n| n.disk_bytes), None);
        assert_eq!(rig.jobs().len(), 1, "{disk:?}: the job was not made");
        assert_eq!(
            submits(&rig.fake.calls()).len(),
            1,
            "{disk:?}: the action was tried again"
        );
    }
}

/// Catches the refusal rule swallowing every failure of a submit: a status that is not about
/// the job and not the service's load or its refusal to serve this frontend
/// (`FAILED_PRECONDITION`, `ALREADY_EXISTS`) is still the farm's to run again, and ends as
/// UNAVAILABLE once its attempts are spent, after three submits.
#[tokio::test]
async fn a_refusal_that_is_not_about_the_job_is_still_infrastructure() {
    for refused in [Code::FailedPrecondition, Code::AlreadyExists] {
        let rig = Rig::start(&[HOST], |_| {}).await;
        for _ in 0..4 {
            rig.fake.inject_on(
                "SubmitJob",
                Fault::Status {
                    code: refused,
                    message: "not for you".to_owned(),
                },
            );
        }
        let mut caller = rig.submit(3);
        let finished = caller.done().await;
        assert_eq!(
            code(&finished),
            Code::Unavailable,
            "{refused:?}: {finished:?}"
        );
        assert!(
            message(&finished).contains("the job service did not take the job"),
            "{}",
            message(&finished)
        );
        assert!(rig.jobs().is_empty());
        assert_eq!(
            submits(&rig.fake.calls()).len(),
            3,
            "{refused:?}: the action was tried once and again twice"
        );
    }
}
