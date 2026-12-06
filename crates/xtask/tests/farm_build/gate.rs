//! `cargo xtask farm-gate` end to end, a module of the farm build's test target: the verb is run as a process in a scratch directory that
//! stands for the repository, with `--buck2` naming the stand-in (src/bin/xtask_fake/buck2.rs,
//! linked as `buck2`), which answers each call from the files `buck2-<verb>.{stdout,stderr,status}`
//! of that directory and records the calls it got (`buck2.calls`). Each test reads the verb's exit
//! status and words, those calls, and the `.deb` the verb copied for the black-box package. Nothing
//! here reaches a network or a build farm.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use kbf_testkit::dir::TestDir;
use sha2::Digest as _;

const FAKE: &str = env!("CARGO_BIN_EXE_xtask-fake");
const XTASK: &str = env!("CARGO_BIN_EXE_xtask");

/// What buck2 prints for a key that is set.
const SET: &str = r#"{"buildrules_re.linux_x86_64_properties":"OSFamily=Linux,ISA=x86-64"}"#;
/// The black-box tests the query finds.
const TESTS: &str = "kbf//crates/kbf-blackbox:drain\nkbf//crates/kbf-blackbox:start\n";
/// A farm summary line.
const FARM: &str = "Commands: 574 (cached: 571, remote: 3, local: 0)";
/// The tally of the two tests, both passed.
const TWO: &str = "Tests finished: Pass 2. Fail 0. Timeout 0. Fatal 0. Skip 0. Omit 0. \
                   Infra Failure 0. Build failure 0";
/// The calls of a gate that ran to its end.
const ALL: [&str; 5] = [
    "audit config buildrules_re.linux_x86_64_properties --style json",
    "uquery -c blackbox.kbf_deb=candidate/kbf.deb kind('_blackbox_test', //crates/kbf-blackbox:)",
    "build -c blackbox.kbf_deb=candidate/kbf.deb //crates/kbf-executor-contract:test",
    "test -c blackbox.kbf_deb=candidate/kbf.deb kbf//crates/kbf-blackbox:drain kbf//crates/kbf-blackbox:start",
    "kill",
];
/// The bytes of the `.deb` under test.
const DEB: &str = "the package the release will publish";
/// Its file name, as the run's artifacts hold it.
const DEB_NAME: &str = "kbf-0123-linux-x86_64.deb";

/// A directory standing for the repository, the stand-in beside it, and the run's files.
struct Rig {
    root: TestDir,
    bin: TestDir,
    dist: TestDir,
}

impl Rig {
    /// A fresh rig named `name`, whose stand-in answers every call of a green gate.
    fn new(name: &str) -> Rig {
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let rig = Rig {
            root: TestDir::under(tmp.join("xtask-farm-gate"), &format!("root-{name}")),
            bin: TestDir::under(tmp.join("xtask-farm-gate"), &format!("bin-{name}")),
            dist: TestDir::under(tmp.join("xtask-farm-gate"), &format!("dist-{name}")),
        };
        std::fs::hard_link(FAKE, rig.bin.join("buck2")).expect("link the stand-in");
        std::fs::create_dir_all(rig.root.join("crates/kbf-blackbox")).expect("package");
        std::fs::write(rig.deb(), DEB).expect("deb");
        rig.sums(&format!("{}  {DEB_NAME}\n", sha256(DEB)));
        rig.answer("audit.stdout", SET);
        rig.answer("uquery.stdout", TESTS);
        rig.answer("build.stderr", &format!("[t] {FARM}\nBUILD SUCCEEDED\n"));
        rig.answer("test.stderr", &format!("[t] {FARM}\n{TWO}\n"));
        rig
    }

    /// The `.deb` of the run.
    fn deb(&self) -> PathBuf {
        self.dist.join(DEB_NAME)
    }

    /// Writes the run's SHA256SUMS.
    fn sums(&self, text: &str) {
        std::fs::write(self.dist.join("SHA256SUMS"), text).expect("sums");
    }

    /// Writes the answer file `buck2-<what>` of the stand-in.
    fn answer(&self, what: &str, text: &str) {
        std::fs::write(self.root.join(format!("buck2-{what}")), text).expect("answer");
    }

    /// The gate's flags, `--buck2` naming `buck2`.
    fn args_with(&self, buck2: &Path, blackbox: &str) -> Vec<String> {
        let path = |p: &Path| p.to_str().expect("utf-8").to_owned();
        [
            "farm-gate",
            "--buck2",
            &path(buck2),
            "--deb",
            &path(&self.deb()),
            "--sums",
            &path(&self.dist.join("SHA256SUMS")),
            "--build",
            "//crates/kbf-executor-contract:test",
            "--blackbox",
            blackbox,
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// The gate, run in the repository.
    fn gate(&self) -> Output {
        self.gate_with(&self.bin.join("buck2"), "//crates/kbf-blackbox:")
    }

    /// The gate with another buck2 or package.
    fn gate_with(&self, buck2: &Path, blackbox: &str) -> Output {
        Command::new(XTASK)
            .current_dir(self.root.path())
            .args(self.args_with(buck2, blackbox))
            .output()
            .expect("run xtask")
    }

    /// The calls the stand-in got.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("buck2.calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The `.deb` the verb copied for the package, if any.
    fn candidate(&self) -> Option<String> {
        std::fs::read_to_string(self.root.join("crates/kbf-blackbox/candidate/kbf.deb")).ok()
    }
}

/// The sha256 of `text`, in hex.
fn sha256(text: &str) -> String {
    hex::encode(sha2::Sha256::digest(text))
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Asserts the gate failed with status 1, saying `words`, after exactly `calls`.
fn red(rig: &Rig, o: &Output, words: &str, calls: &[&str]) {
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stderr(o).contains(words), "{words}\n{o:?}");
    assert_eq!(rig.calls(), calls, "{o:?}");
}

#[test]
fn a_gate_whose_tests_all_pass_on_the_farm_prints_the_summaries_and_stops_buck2() {
    // Catches: a step skipped or run out of order, the candidate config left off a call (the
    // tests would run the pinned release, not the run's package), the `.deb` not copied where the
    // package reads it, buck2's log not passed through, or a daemon left running.
    let rig = Rig::new("green");
    let o = rig.gate();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(stdout(&o), format!("{FARM}\n{FARM}\n{TWO}\n"));
    assert!(stderr(&o).contains(&format!("[t] {FARM}\n{TWO}")), "{o:?}");
    assert_eq!(rig.calls(), ALL);
    assert_eq!(rig.candidate().as_deref(), Some(DEB));
}

#[test]
fn a_deb_that_is_not_the_listed_one_is_refused_before_buck2_runs() {
    // Catches: a gate that tests a file other than the one the release will publish: one the sums
    // do not list, one whose bytes differ from its line, or sums that cannot be read or are not
    // sums. buck2 is not asked anything, nothing is copied, and the daemon is still stopped.
    let rig = Rig::new("unlisted");
    rig.sums(&format!("{}  kbf-other-linux-x86_64.deb\n", sha256(DEB)));
    red(
        &rig,
        &rig.gate(),
        &format!("{DEB_NAME} is not the file the run's SHA256SUMS lists: it has no line"),
        &["kill"],
    );
    rig.sums(&format!("{}  {DEB_NAME}\n", sha256("other bytes")));
    let o = rig.gate();
    red(
        &rig,
        &o,
        &format!(
            "its sha256 is {}, the line's {}",
            sha256(DEB),
            sha256("other bytes")
        ),
        &["kill", "kill"],
    );
    rig.sums("not a sums file\n");
    red(
        &rig,
        &rig.gate(),
        "is not a SHA256SUMS file: line 1:",
        &["kill", "kill", "kill"],
    );
    std::fs::remove_file(rig.dist.join("SHA256SUMS")).expect("remove");
    red(
        &rig,
        &rig.gate(),
        "SHA256SUMS: ",
        &["kill", "kill", "kill", "kill"],
    );
    rig.sums(&format!("{}  {DEB_NAME}\n", sha256(DEB)));
    std::fs::remove_file(rig.deb()).expect("remove");
    red(&rig, &rig.gate(), &format!("{DEB_NAME}: "), &["kill"; 5]);
    assert_eq!(rig.candidate(), None);
}

#[test]
fn a_package_that_is_not_a_package_pattern_is_refused() {
    // Catches: `--blackbox` naming one target, or a recursive pattern, taken for the package the
    // candidate is copied into.
    let rig = Rig::new("pattern");
    red(
        &rig,
        &rig.gate_with(&rig.bin.join("buck2"), "//crates/kbf-blackbox:start"),
        "--blackbox \"//crates/kbf-blackbox:start\" is not a package `//<dir>:`",
        &["kill"],
    );
    assert_eq!(rig.candidate(), None);
}

#[test]
fn a_buck2_with_no_farm_fails_before_anything_runs() {
    // Catches: a gate that runs where buck2 has no worker property set (it would run nothing on
    // the farm), or that goes on after the audit itself failed.
    let rig = Rig::new("no-farm");
    rig.answer("audit.stdout", "{}");
    red(
        &rig,
        &rig.gate(),
        "buildrules_re.linux_x86_64_properties is empty",
        &[ALL[0], "kill"],
    );
    rig.answer("audit.status", "3");
    red(
        &rig,
        &rig.gate(),
        "`buck2 audit config buildrules_re.linux_x86_64_properties --style json` ended with a failure status",
        &[ALL[0], "kill", ALL[0], "kill"],
    );
    assert_eq!(rig.candidate(), None);
}

#[test]
fn a_buck2_that_cannot_be_started_says_so() {
    // Catches: a missing buck2 reported as anything but the program it could not start.
    let rig = Rig::new("no-buck2");
    let missing = rig.bin.join("not-buck2");
    let o = rig.gate_with(&missing, "//crates/kbf-blackbox:");
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(
        stderr(&o).contains(&format!("cannot run {missing:?}")),
        "{o:?}"
    );
}

#[test]
fn a_package_with_no_black_box_test_or_a_failed_query_fails() {
    // Catches: a gate that passes because it found nothing to run (an empty query, a package whose
    // tests were removed), or that goes on after its query failed.
    let rig = Rig::new("no-tests");
    rig.answer("uquery.stdout", "\n");
    red(
        &rig,
        &rig.gate(),
        "//crates/kbf-blackbox: holds no `blackbox_test`: the gate would run nothing",
        &[ALL[0], ALL[1], "kill"],
    );
    rig.answer("uquery.status", "2");
    red(
        &rig,
        &rig.gate(),
        "`buck2 uquery -c blackbox.kbf_deb=candidate/kbf.deb kind('_blackbox_test', //crates/kbf-blackbox:)` ended with a failure status",
        &[ALL[0], ALL[1], "kill", ALL[0], ALL[1], "kill"],
    );
}

#[test]
fn a_red_contract_build_fails_the_gate_before_the_black_box_tests() {
    // Catches: a failed build of the contract tests (a test that failed leaves no `.passed`
    // marker) let through, or the black-box tests run after it.
    let rig = Rig::new("red-build");
    rig.answer("build.status", "1");
    red(
        &rig,
        &rig.gate(),
        "`buck2 build -c blackbox.kbf_deb=candidate/kbf.deb //crates/kbf-executor-contract:test` ended with a failure status",
        &[ALL[0], ALL[1], ALL[2], "kill"],
    );
}

#[test]
fn a_build_or_test_run_that_is_not_all_on_the_farm_fails() {
    // Catches: an action run on the runner (`local` not 0), or a log with no summary line, read as
    // a farm run, for the build and for the tests.
    let rig = Rig::new("local");
    rig.answer(
        "build.stderr",
        "Commands: 3 (cached: 0, remote: 1, local: 2)\n",
    );
    red(
        &rig,
        &rig.gate(),
        "`Commands: 3 (cached: 0, remote: 1, local: 2)`: actions ran on this machine",
        &ALL[..3].iter().copied().chain(["kill"]).collect::<Vec<_>>(),
    );
    let rig = Rig::new("no-summary");
    rig.answer("build.stderr", "BUILD SUCCEEDED\n");
    red(
        &rig,
        &rig.gate(),
        "`buck2 build` printed no summary line",
        &[ALL[0], ALL[1], ALL[2], "kill"],
    );
    let rig = Rig::new("test-local");
    rig.answer(
        "test.stderr",
        &format!("Commands: 9 (cached: 0, remote: 0, local: 9)\n{TWO}\n"),
    );
    red(
        &rig,
        &rig.gate(),
        "`Commands: 9 (cached: 0, remote: 0, local: 9)`: actions ran on this machine",
        &ALL,
    );
    let rig = Rig::new("test-no-summary");
    rig.answer("test.stderr", &format!("{TWO}\n"));
    red(
        &rig,
        &rig.gate(),
        "`buck2 test` printed no summary line",
        &ALL,
    );
}

#[test]
fn a_black_box_test_that_did_not_pass_fails_the_gate_with_the_tally() {
    // Catches: a failed, timed-out, skipped or omitted test, a test that never ran (`NO TESTS
    // RAN`, which buck2 ends with status 0), or a run with no tally, let through; and a red run
    // reported without its tally.
    let rig = Rig::new("red-test");
    let red_tally = "Tests finished: Pass 1. Fail 1. Timeout 0. Fatal 0. Skip 0. Omit 0. \
                     Infra Failure 0. Build failure 0";
    rig.answer("test.stderr", &format!("[t] {FARM}\n{red_tally}\n"));
    rig.answer("test.status", "32");
    red(
        &rig,
        &rig.gate(),
        &format!("`{red_tally}`: not 2 passes and nothing else"),
        &ALL,
    );
    let rig = Rig::new("no-tests-ran");
    let none = "Tests finished: Pass 0. Fail 0. Timeout 0. Fatal 0. Skip 0. Omit 0. \
                Infra Failure 0. Build failure 0";
    rig.answer(
        "test.stderr",
        &format!("[t] {FARM}\n{none}\nNO TESTS RAN\n"),
    );
    red(
        &rig,
        &rig.gate(),
        &format!("`{none}`: not 2 passes and nothing else"),
        &ALL,
    );
    let rig = Rig::new("no-tally");
    rig.answer("test.stderr", &format!("[t] {FARM}\n"));
    rig.answer("test.status", "3");
    red(
        &rig,
        &rig.gate(),
        "`buck2 test` printed no `Tests finished:` line",
        &ALL,
    );
}

#[test]
fn a_test_run_that_fails_with_every_test_passed_still_fails() {
    // Catches: a failure status of `buck2 test` (an error after the tests, a test of another
    // label) ignored because the tally looks green.
    let rig = Rig::new("status");
    rig.answer("test.status", "1");
    red(
        &rig,
        &rig.gate(),
        "`buck2 test -c blackbox.kbf_deb=candidate/kbf.deb kbf//crates/kbf-blackbox:drain kbf//crates/kbf-blackbox:start` ended with a failure status",
        &ALL,
    );
}

#[test]
fn a_package_directory_the_candidate_cannot_be_copied_into_fails() {
    // Catches: a copy that failed (the package's `candidate` path is a file, or the package is not
    // there) passed over, so the tests would run whatever file was there before, or the pin.
    let rig = Rig::new("no-copy");
    std::fs::write(rig.root.join("crates/kbf-blackbox/candidate"), "a file").expect("file");
    red(
        &rig,
        &rig.gate(),
        "crates/kbf-blackbox/candidate: ",
        &[ALL[0], "kill"],
    );
    let rig = Rig::new("copy-onto-dir");
    std::fs::create_dir_all(rig.root.join("crates/kbf-blackbox/candidate/kbf.deb")).expect("dir");
    red(&rig, &rig.gate(), "candidate/kbf.deb: ", &[ALL[0], "kill"]);
}
