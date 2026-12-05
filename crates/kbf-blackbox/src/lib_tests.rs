use super::*;

#[test]
fn the_program_runs_the_driver_with_its_own_command_line() {
    // The test binary's command line is no driver's (a test name, nextest's flags) or names no
    // Postgres server, and the directory of the test binary holds no `pg_run`: the driver says
    // so and gives exit 2, having run no case.
    let code = main();
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
}
