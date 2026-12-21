//! A tree job whose Command was killed: the object is committed as for any run, and the exit
//! code says whether the Command was killed (its deadline, or a SIGKILL from outside the task)
//! or ended on its own.

use super::*;
use crate::task::main_with;

/// The exit code of a run whose Command was killed and whose object was committed.
const KILLED: u8 = 16;

/// Lays out a tree for `argv` under a fresh scratch directory `name`, runs it through the
/// binary's entry point with `extra` flags into a put directory beside it, and returns the exit
/// code and the manifest of the committed object.
async fn run_to_end(name: &str, argv: &[&str], extra: &[&str]) -> (ExitCode, TaskManifest) {
    let dir = scratch(name);
    let command = command(argv, "", &[]);
    let digest = lay_out(&dir, &action_of(&command), &command);
    let out = dir.join("put");
    std::fs::create_dir(&out).expect("put");
    let put_flag = format!("--out-dir={}", out.display());
    let mut args = vec!["--stage-and-commit", put_flag.as_str()];
    args.extend_from_slice(extra);
    let code = main_with(&flags(&dir, &digest, &args).expect("flags")).await;
    let object = std::fs::read(out.join("pack")).expect("the object is committed");
    (code, out_dir::read_one_pass(&object).0)
}

/// Asserts that a Command the task kills at its deadline (a `sleep` far past a deadline of 0)
/// has its object committed with the deadline's exit code 137 in the manifest, and that the task
/// exits 16, not 0: the job did not end cleanly, so the job service learns nothing from it.
#[tokio::test]
async fn a_command_killed_at_its_deadline_is_committed_and_exits_16() {
    let (code, manifest) =
        run_to_end("killed-deadline", &["/bin/sleep", "600"], &["--deadline-ms=0"]).await;
    assert_eq!(code, ExitCode::from(KILLED));
    assert_eq!(manifest.exit_code, 137);
}

/// Asserts that a Command a SIGKILL ended that the task did not send (here it kills its own
/// process group, as the kernel's out-of-memory killer would kill it) is committed with exit code
/// 137 in the manifest, and the task exits 16.
#[tokio::test]
async fn a_command_a_sigkill_from_outside_ended_is_committed_and_exits_16() {
    let (code, manifest) = run_to_end("killed-outside", &["/bin/kill", "-KILL", "0"], &[]).await;
    assert_eq!(code, ExitCode::from(KILLED));
    assert_eq!(manifest.exit_code, 137);
}

/// Asserts that a Command's own failures still exit 0 with their code in the manifest: a
/// nonzero exit, and death on a signal other than SIGKILL (SIGSEGV, SIGABRT, SIGTERM). Those are
/// the action's, and the job service is to count them.
#[tokio::test]
async fn a_command_that_fails_or_dies_on_another_signal_exits_0() {
    for (name, argv, exit_code) in [
        ("own-exit", vec!["/usr/bin/false"], 1),
        ("own-segv", vec!["/bin/kill", "-SEGV", "0"], 128 + 11),
        ("own-abrt", vec!["/bin/kill", "-ABRT", "0"], 128 + 6),
        ("own-term", vec!["/bin/kill", "-TERM", "0"], 128 + 15),
    ] {
        let (code, manifest) = run_to_end(name, &argv, &[]).await;
        assert_eq!(code, ExitCode::SUCCESS, "{argv:?}");
        assert_eq!(manifest.exit_code, exit_code, "{argv:?}");
    }
}

/// Asserts that a Command that ends cleanly before its deadline exits 0.
#[tokio::test]
async fn a_command_that_ends_before_its_deadline_exits_0() {
    let (code, manifest) =
        run_to_end("clean", &["/usr/bin/true"], &["--deadline-ms=600000"]).await;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(manifest.exit_code, 0);
}
