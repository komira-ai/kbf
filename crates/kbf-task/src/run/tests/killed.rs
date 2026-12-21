//! A run SIGKILL ended: the deadline's kill, or one this tool did not send. Both a job's
//! Command and a sandboxed one (with no relay, so the program is the process waited for).

use super::*;

/// Catches a deadline's kill not reported as killed: a job's Command, and a sandboxed one,
/// that the deadline ended are killed, timed out, with exit code 137.
#[tokio::test]
async fn a_run_the_deadline_ended_is_killed() {
    let sleep = program(&["/bin/sleep", "600"]);
    let rig = Rig::new("killed-deadline-job");
    let job = rig.run_job(&sleep, Duration::ZERO).await.expect("ran");
    let rig = Rig::new("killed-deadline-sandbox");
    let sandboxed = rig.run(&sleep, Duration::ZERO).await.expect("ran");
    for ran in [job, sandboxed] {
        assert!(ran.killed);
        assert!(ran.timed_out);
        assert_eq!(ran.exit_code, TIMED_OUT_EXIT_CODE);
    }
}

/// Catches a SIGKILL this tool did not send (the program kills its own process group, as the
/// kernel's out-of-memory killer would kill it) not reported as killed: killed, not timed out,
/// exit code 137.
#[tokio::test]
async fn a_run_a_sigkill_from_outside_ended_is_killed_and_not_timed_out() {
    let kill = program(&["/bin/kill", "-KILL", "0"]);
    let rig = Rig::new("killed-outside-job");
    let job = rig.run_job(&kill, LONG).await.expect("ran");
    let rig = Rig::new("killed-outside-sandbox");
    let sandboxed = rig.run(&kill, LONG).await.expect("ran");
    for ran in [job, sandboxed] {
        assert!(ran.killed);
        assert!(!ran.timed_out);
        assert_eq!(ran.exit_code, 128 + 9);
    }
}

/// Catches the program's own endings reported as killed: an exit 0 or 1, and death on SIGSEGV,
/// SIGABRT or SIGTERM, are not.
#[tokio::test]
async fn a_run_that_exits_or_dies_on_another_signal_is_not_killed() {
    for (name, argv, exit_code) in [
        ("own-true", vec!["/usr/bin/true"], 0),
        ("own-false", vec!["/usr/bin/false"], 1),
        ("own-segv", vec!["/bin/kill", "-SEGV", "0"], 128 + 11),
        ("own-abrt", vec!["/bin/kill", "-ABRT", "0"], 128 + 6),
        ("own-term", vec!["/bin/kill", "-TERM", "0"], 128 + 15),
    ] {
        let ran = Rig::new(name)
            .run_job(&program(&argv), LONG)
            .await
            .expect("ran");
        assert!(!ran.killed, "{argv:?}");
        assert!(!ran.timed_out, "{argv:?}");
        assert_eq!(ran.exit_code, exit_code, "{argv:?}");
    }
}
