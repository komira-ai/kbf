use super::*;
use kbf_testkit::dir::TestDir;

#[tokio::test]
async fn the_schema_step_names_the_database_and_fails_with_what_the_check_said() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-schema-step");
    // The test binary as `kbf`: it takes none of boot-check's flags and exits 101, so the step
    // fails with that status, after writing the file the check is pointed at.
    let program = std::env::current_exe().expect("the test binary");
    let why = schema(&program, dir.path(), "postgresql://postgres@h/d\"x")
        .await
        .expect_err("the check did not pass")
        .0;
    assert!(
        why.starts_with("kbf boot-check (exit status: 101): "),
        "{why}"
    );
    let written = std::fs::read_to_string(dir.path().join("installer.toml")).expect("written");
    assert_eq!(written, "database = \"postgresql://postgres@h/d\\\"x\"\n");
}

#[tokio::test]
async fn a_schema_step_whose_program_is_not_there_says_which() {
    let dir = TestDir::under(std::env::temp_dir(), "kbf-blackbox-schema-no-kbf");
    let missing = dir.path().join("no-such-kbf");
    let why = schema(&missing, dir.path(), "postgresql://postgres@h/d")
        .await
        .expect_err("not there")
        .0;
    assert!(
        why.starts_with(&format!("run {} boot-check: ", missing.display())),
        "{why}"
    );
}
