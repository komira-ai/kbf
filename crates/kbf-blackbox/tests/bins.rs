//! The crate's two programs, run as programs: each `main` only forwards to the library, and
//! its exit status is the library's answer.

use std::process::{Command, Stdio};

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
