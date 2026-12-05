//! The crate from outside: its two programs, run as programs (each `main` only forwards to the
//! library, and its exit status is the library's answer), and the driver's command line through
//! `drive`, the library entry the driver's program and the case tests share.

use std::path::Path;
use std::process::{Command, Stdio};

use kbf_blackbox::driver::drive;
use kbf_blackbox::frontend::Frontend;
use kbf_blackbox::postgres::Server;
use kbf_blackbox::rig::Setup;
use kbf_testkit::dir::TestDir;

/// Asserts that `kbf-blackbox --help` prints the driver's usage and exits 0.
///
/// Catches a `main` that does not forward the command line or the driver's exit status.
#[test]
fn the_driver_forwards_its_command_line_and_exit_status() {
    let out = Command::new(env!("CARGO_BIN_EXE_kbf-blackbox"))
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .expect("ran the driver");
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("--postgres-url"), "{said}");
}

/// Asserts that the SeaweedFS stand-in with no `-s3.port=` says so and exits 2.
///
/// Catches a stand-in that serves, or exits 0, without the port the driver gives it.
#[test]
fn the_seaweedfs_stand_in_refuses_a_command_line_with_no_port() {
    let out = Command::new(env!("CARGO_BIN_EXE_kbf-blackbox-weed-stand-in"))
        .arg("server")
        .stdin(Stdio::null())
        .output()
        .expect("ran the stand-in");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert_eq!(said, "weed stand-in: no -s3.port=<port>\n");
}

/// Asserts that a program under test that exits before its start line is reported as exited,
/// with its status and what it said on stderr.
///
/// Catches a frontend that dies at start being waited for until the hang guard, or reported
/// without its last words.
#[tokio::test]
async fn a_program_that_exits_before_its_start_line_is_reported_with_what_it_said() {
    let program = Path::new(env!("CARGO_BIN_EXE_kbf-blackbox-weed-stand-in"));
    let mut child = Frontend::spawn(program, &["server".to_owned()], "t").expect("spawned");
    let why = child.started().await.expect_err("it exits").0;
    assert!(
        why.starts_with("the frontend exited (exit status: 2) before its start line: "),
        "{why}"
    );
    assert!(why.contains("weed stand-in: no -s3.port=<port>"), "{why}");
}

/// The driver's exit code and report for `args` (after the program's name), run from `beside`.
fn driven(args: &[&str], beside: &Path) -> (u8, String) {
    let mut line = vec!["kbf-blackbox".to_owned()];
    line.extend(args.iter().map(|a| (*a).to_owned()));
    let mut out = Vec::new();
    let code = drive(&line, beside, &mut out);
    (code, String::from_utf8_lossy(&out).into_owned())
}

/// Asserts that a command line the driver cannot read is exit 2 naming the flag, and `--help`
/// exit 0, its usage showing `--postgres-url` and hiding `--from-pg-run`.
#[test]
fn a_command_line_it_cannot_read_is_exit_2_and_help_is_exit_0() {
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), "kbf-blackbox-driver-flags");
    let (code, said) = driven(&["--no-such-flag"], dir.path());
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("--no-such-flag"), "{said}");
    let (code, said) = driven(&["--help"], dir.path());
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("--postgres-url"), "{said}");
    assert!(!said.contains("--from-pg-run"), "{said}");
}

/// Asserts that with no Postgres server named and no `pg_run` beside it the driver says so with
/// exit 2; that told it runs under `pg_run` it reads only pg_run's variable; and that the flag
/// and `--from-pg-run` are refused together.
#[test]
fn with_no_server_named_and_no_pg_run_beside_it_says_so() {
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), "kbf-blackbox-driver-no-server");
    let (code, said) = driven(&["--scratch", "unused"], dir.path());
    assert_eq!(code, 2);
    assert_eq!(
        said,
        "kbf-blackbox: no Postgres server: give --postgres-url, or run the driver beside pg_run\n"
    );
    // Told it runs under pg_run, it reads pg_run's variable, which nothing here sets.
    let (code, said) = driven(&["--from-pg-run"], dir.path());
    assert_eq!(code, 2);
    assert!(
        said.starts_with("kbf-blackbox: pg_run's KBF_BLACKBOX_POSTGRES_URL: "),
        "{said}"
    );
    // The server is the flag's or pg_run's, never both.
    let (code, said) = driven(
        &["--from-pg-run", "--postgres-url=postgres://h/d"],
        dir.path(),
    );
    assert_eq!(code, 2);
    assert!(said.contains("cannot be used with"), "{said}");
}

/// Asserts that with no server named and a `pg_run` beside it, the driver runs itself again
/// under it and gives its exit code as its own; and that a `pg_run` that cannot be run is exit 1
/// naming why.
#[test]
fn with_no_server_named_it_runs_itself_again_under_the_pg_run_beside_it() {
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), "kbf-blackbox-driver-pg-run");
    // The test binary as `pg_run`: it takes none of pg_run's flags, says so and exits 101, which
    // the driver gives as its own code.
    let program = std::env::current_exe().expect("the test binary");
    std::os::unix::fs::symlink(program, dir.path().join("pg_run")).expect("linked");
    let (code, said) = driven(&["--case=start-store-down"], dir.path());
    assert_eq!(code, 101, "{said}");
    assert_eq!(said, "kbf-blackbox: under pg_run: Ok(Some(101))\n");
    // A `pg_run` that is there but is no program the system can start.
    let unrunnable = dir.path().join("unrunnable");
    std::fs::create_dir(&unrunnable).expect("made");
    std::fs::write(unrunnable.join("pg_run"), "").expect("written");
    let (code, said) = driven(&["--case=start-store-down"], &unrunnable);
    assert_eq!(code, 1, "{said}");
    assert!(
        said.starts_with("kbf-blackbox: under pg_run: Err("),
        "{said}"
    );
}

/// Asserts that a case name the driver has no case for fails, naming the cases there are.
#[tokio::test]
async fn an_unknown_case_fails_naming_the_cases() {
    let dir = TestDir::under(env!("CARGO_TARGET_TMPDIR"), "kbf-blackbox-unknown-case");
    let setup = Setup {
        kbf: dir.path().join("kbf"),
        commit: String::new(),
        postgres: Server::new("postgres://localhost/postgres"),
        weed: None,
        scratch: dir.path().join("scratch"),
    };
    let why = kbf_blackbox::cases::run("no-such-case", &setup)
        .await
        .expect_err("unknown")
        .0;
    assert!(
        why.starts_with("no case \"no-such-case\"; the cases are "),
        "{why}"
    );
}
