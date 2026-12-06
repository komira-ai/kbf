use super::*;

#[test]
fn the_start_line_names_the_listeners() {
    let line = "kbf-frontend 0.0.170 reapi=127.0.0.1:4100 worker=127.0.0.1:4101 api=127.0.0.1:4102";
    assert_eq!(
        address(line, "reapi="),
        Ok(SocketAddr::from(([127, 0, 0, 1], 4100)))
    );
    assert_eq!(
        address(line, "api="),
        Ok(SocketAddr::from(([127, 0, 0, 1], 4102)))
    );
    assert_eq!(
        address("kbf-frontend reapi=nowhere", "reapi="),
        Err(Fail::new(
            "no address reapi= in the start line \"kbf-frontend reapi=nowhere\""
        ))
    );
}

#[tokio::test]
async fn a_child_that_exits_before_its_start_line_is_reported_with_what_it_said() {
    // The test binary itself, with a flag it does not take: it says so on stderr and exits.
    let program = std::env::current_exe().expect("the test binary");
    let mut child =
        Frontend::spawn(&program, &["--no-such-flag".to_owned()], "t").expect("spawned");
    let why = child.started().await.expect_err("it exits").0;
    assert!(
        why.starts_with("the frontend exited (exit status: "),
        "{why}"
    );
    assert!(why.contains("before its start line"), "{why}");
    let status = child.exited(PROMPT).await.expect("exited");
    assert!(!status.success());
    assert_eq!(
        child.terminate(),
        Err(Fail::new("the frontend's process id")),
        "a reaped child is not signalled"
    );
}

#[tokio::test]
async fn a_start_line_without_the_listeners_is_refused() {
    // The test binary lists its tests on stdout: a first line that names no listener.
    let program = std::env::current_exe().expect("the test binary");
    let args = ["--list".to_owned(), "--format=terse".to_owned()];
    let mut child = Frontend::spawn(&program, &args, "t").expect("spawned");
    let why = child.started().await.expect_err("no listener").0;
    assert!(
        why.starts_with("no address reapi= in the start line "),
        "{why}"
    );
    assert!(child.exited(PROMPT).await.expect("exited").success());
    assert_eq!(child.stderr(), "");
}

#[test]
fn a_program_that_is_not_there_is_not_started() {
    let dir = kbf_testkit::dir::TestDir::under(std::env::temp_dir(), "kbf-blackbox-no-program");
    let missing = dir.path().join("no-such-program");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let _entered = runtime.enter();
    let why = Frontend::spawn(&missing, &[], "t")
        .expect_err("not there")
        .0;
    assert!(
        why.starts_with(&format!("start {}: ", missing.display())),
        "{why}"
    );
}
