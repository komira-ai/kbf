use super::*;
use kbf_testkit::dir::TestDir;

/// The driver's exit code and report for `args` (after the program's name), run from `beside`.
fn driven(args: &[&str], beside: &Path) -> (u8, String) {
    let mut line = vec!["kbf-blackbox".to_owned()];
    line.extend(args.iter().map(|a| (*a).to_owned()));
    let mut out = Vec::new();
    let code = drive(&line, beside, &mut out);
    (code, String::from_utf8_lossy(&out).into_owned())
}

#[test]
fn a_command_line_it_cannot_read_is_exit_2_and_help_is_exit_0() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-flags");
    let (code, said) = driven(&["--no-such-flag"], dir.path());
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("--no-such-flag"), "{said}");
    let (code, said) = driven(&["--help"], dir.path());
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("--postgres-url"), "{said}");
    assert!(!said.contains("--from-pg-run"), "{said}");
}

#[test]
fn with_no_server_named_and_no_pg_run_beside_it_says_so() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-no-server");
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

#[test]
fn with_no_server_named_it_runs_itself_again_under_the_pg_run_beside_it() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-pg-run");
    // The test binary as `pg_run`: it takes none of pg_run's flags, says so and exits 101, which
    // the driver gives as its own code.
    let program = std::env::current_exe().expect("the test binary");
    std::os::unix::fs::symlink(program, dir.path().join("pg_run")).expect("linked");
    let (code, said) = driven(&["--case=start-store-down"], dir.path());
    assert_eq!(code, 101, "{said}");
    assert_eq!(said, "kbf-blackbox: under pg_run: Ok(Some(101))\n");
    let mut out = Vec::new();
    let code = under_pg_run(
        &dir.path().join("no-such-pg-run"),
        dir.path(),
        &[],
        &mut out,
    );
    assert_eq!(code, 1);
    let said = String::from_utf8_lossy(&out);
    assert!(
        said.starts_with("kbf-blackbox: under pg_run: Err("),
        "{said}"
    );
}

#[test]
fn the_cases_are_those_named_else_those_listed_beside_else_all_and_each_must_be_one() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-cases");
    let all: Vec<String> = crate::cases::ALL.iter().map(|c| (*c).to_owned()).collect();
    assert_eq!(chosen(Vec::new(), dir.path()), Ok(all));
    std::fs::write(
        dir.path().join("cases"),
        "drain-bound\ndrain-second-sigterm\n",
    )
    .expect("written");
    assert_eq!(
        chosen(Vec::new(), dir.path()),
        Ok(vec![
            "drain-bound".to_owned(),
            "drain-second-sigterm".to_owned()
        ])
    );
    assert_eq!(
        chosen(vec!["start-store-down".to_owned()], dir.path()),
        Ok(vec!["start-store-down".to_owned()])
    );
    let why = chosen(vec!["no-such-case".to_owned()], dir.path())
        .expect_err("unknown")
        .0;
    assert!(
        why.starts_with("no case [\"no-such-case\"]; the cases are start-store-faults, "),
        "{why}"
    );
    let (code, said) = driven(
        &[
            "--postgres-url=postgres://localhost/postgres",
            "--case=no-such-case",
        ],
        dir.path(),
    );
    assert_eq!(code, 2);
    assert!(
        said.starts_with("kbf-blackbox: no case [\"no-such-case\"]"),
        "{said}"
    );
}

#[test]
fn a_binary_that_does_not_say_its_commit_is_refused() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-commit");
    let missing = dir.path().join("no-such-kbf");
    let why = commit_of(&missing).expect_err("not there").0;
    assert!(
        why.starts_with(&format!("run {} --version --json: ", missing.display())),
        "{why}"
    );
    // The test binary takes no `--version`: it prints nothing on stdout, which is no JSON.
    let program = std::env::current_exe().expect("the test binary");
    let why = commit_of(&program).expect_err("no JSON").0;
    assert!(
        why.starts_with(&format!("{} --version --json: ", program.display())),
        "{why}"
    );
    // With no --scratch and no --kbf: a directory of its own in the temporary directory, and the
    // binary under the root.
    let root = dir.path().join("root");
    let root = root.display().to_string();
    let (code, said) = driven(
        &["--postgres-url=postgres://localhost/postgres", &root],
        dir.path(),
    );
    assert_eq!(code, 2);
    let kbf = Path::new(&root).join("usr/bin/kbf");
    assert!(
        said.starts_with(&format!(
            "kbf-blackbox: run {} --version --json: ",
            kbf.display()
        )),
        "{said}"
    );
    let mut own = std::env::temp_dir();
    own.push(format!("kbf-blackbox-{}", std::process::id()));
    std::fs::remove_dir(&own).expect("the driver's own directory, made and empty");
}

#[test]
fn a_case_is_reported_pass_or_fail_with_its_reason() {
    assert_eq!(report("drain-bound", &Ok(())), "PASS drain-bound");
    assert_eq!(
        report("drain-bound", &Err(Fail::new("the frontend exited"))),
        "FAIL drain-bound: the frontend exited"
    );
}

#[tokio::test]
async fn an_unknown_case_fails_naming_the_cases() {
    let setup = Setup {
        kbf: PathBuf::from("kbf"),
        commit: String::new(),
        postgres: Server::new("postgres://localhost/postgres"),
        weed: None,
        scratch: PathBuf::from("scratch"),
    };
    let why = crate::cases::run("no-such-case", &setup)
        .await
        .expect_err("unknown")
        .0;
    assert!(
        why.starts_with("no case \"no-such-case\"; the cases are "),
        "{why}"
    );
}

#[test]
fn a_seaweedfs_archive_that_cannot_be_unpacked_is_exit_2() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-driver-bad-archive");
    let archive = dir.path().join("no-such-archive.tar.gz");
    let (code, said) = driven(
        &[
            "--postgres-url=postgres://postgres@localhost/postgres",
            &format!("--seaweedfs={}", archive.display()),
            &format!("--scratch={}", dir.path().join("scratch").display()),
            "--case=start-store-down",
        ],
        dir.path(),
    );
    assert_eq!(code, 2, "{said}");
    assert!(said.starts_with("kbf-blackbox: "), "{said}");
    assert!(said.contains("no-such-archive.tar.gz"), "{said}");
}
