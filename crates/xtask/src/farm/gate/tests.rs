use super::*;

#[test]
fn the_package_dir_is_the_path_of_a_package_pattern_and_nothing_else() {
    // Catches: a target (`//dir:name`), a recursive pattern, another cell's package, an absolute,
    // empty or `..` path, or a path with a `:` taken for the directory the candidate is copied
    // below, which would put the `.deb` where no BUCK file reads it, or outside the repository.
    assert_eq!(
        package_dir("//crates/kbf-blackbox:"),
        Some("crates/kbf-blackbox")
    );
    assert_eq!(package_dir("//a:"), Some("a"));
    for pattern in [
        "//crates/kbf-blackbox:start",
        "//crates/kbf-blackbox/...",
        "//crates/...:",
        "kbf//crates/kbf-blackbox:",
        "crates/kbf-blackbox:",
        "//crates/kbf-blackbox",
        "//:",
        "///crates:",
        "//crates//kbf-blackbox:",
        "//crates/kbf-blackbox/:",
        "//../crates:",
        "//crates/./kbf-blackbox:",
        "//a:b:",
        "",
    ] {
        assert_eq!(package_dir(pattern), None, "{pattern}");
    }
}

#[test]
fn the_labels_are_the_lines_of_the_query_that_name_a_target() {
    // Catches: a blank line or a note of buck2 taken for a test (it would make the count of passes
    // the gate wants one more than the tests), or a label lost.
    let stdout = "kbf//crates/kbf-blackbox:drain\n\n  kbf//crates/kbf-blackbox:start  \n\
                  [2026-12-05T18:57:06.940-06:00] Network: up 0B  down 0B //x\nBuild ID: 1\n";
    assert_eq!(
        labels(stdout),
        [
            "kbf//crates/kbf-blackbox:drain",
            "kbf//crates/kbf-blackbox:start"
        ]
    );
    assert_eq!(labels(""), Vec::<String>::new());
}

#[test]
fn colours_are_taken_out_and_nothing_else() {
    // Catches: a colour sequence kept (the counts of a terminal's tally would not read), a letter
    // after a sequence dropped, or a sequence that never ends kept.
    assert_eq!(
        plain("Tests finished: \u{1b}[38;5;10mPass 5\u{1b}[39m. Fail 0"),
        "Tests finished: Pass 5. Fail 0"
    );
    assert_eq!(plain("no colour"), "no colour");
    assert_eq!(plain("cut \u{1b}[38;5"), "cut ");
    assert_eq!(plain(""), "");
}

/// The line buck2 printed for five passes, with the colours a terminal gets.
const FIVE: &str = "Tests finished: \u{1b}[38;5;10mPass 5\u{1b}[39m. Fail 0. Timeout 0. Fatal 0. \
                    Skip 0. Omit 0. Infra Failure 0. Build failure 0";

#[test]
fn the_tally_is_the_last_tests_finished_line_and_its_eight_counts() {
    // Catches: a count read from another field, an earlier line read for the last, the colours
    // kept, or a line that gives a count in words or leaves one out read as a tally.
    assert_eq!(
        tally(&format!(
            "[t] Commands: 1 (cached: 1, remote: 0, local: 0)\n{FIVE}\nPASSED\n"
        )),
        Some((
            "Tests finished: Pass 5. Fail 0. Timeout 0. Fatal 0. Skip 0. Omit 0. Infra Failure 0. \
             Build failure 0"
                .to_owned(),
            [5, 0, 0, 0, 0, 0, 0, 0]
        ))
    );
    let red = "Tests finished: Pass 0. Fail 1. Timeout 2. Fatal 3. Skip 4. Omit 5. \
               Infra Failure 6. Build failure 7";
    assert_eq!(
        tally(&format!("{FIVE}\n{red}\n")).map(|(_, c)| c),
        Some([0, 1, 2, 3, 4, 5, 6, 7])
    );
    for log in [
        "",
        "BUILD SUCCEEDED\n",
        "Tests finished: Pass 5. Fail 0\n",
        "Tests finished: Pass 5. Fail 0. Timeout 0. Fatal 0. Skip 0. Omit 0. Infra Failure 0. \
         Build failure 0. Extra 0\n",
        "Tests finished: Pass five. Fail 0. Timeout 0. Fatal 0. Skip 0. Omit 0. Infra Failure 0. \
         Build failure 0\n",
        "Tests finished: Fail 0. Pass 5. Timeout 0. Fatal 0. Skip 0. Omit 0. Infra Failure 0. \
         Build failure 0\n",
        // A readable tally before an unreadable last one: the last one is the run's.
        &format!("{FIVE}\nTests finished: Pass 5.\n"),
    ] {
        assert_eq!(tally(log), None, "{log}");
    }
}

#[test]
fn only_exactly_one_pass_per_test_and_nothing_else_passes() {
    // Catches: a run with fewer or more passes than tests (a test that never ran, `NO TESTS RAN`),
    // or one with any failure, time-out, fatal, skip, omission or infrastructure or build failure,
    // read as green.
    assert!(all_passed(&[5, 0, 0, 0, 0, 0, 0, 0], 5));
    assert!(!all_passed(&[4, 0, 0, 0, 0, 0, 0, 0], 5));
    assert!(!all_passed(&[6, 0, 0, 0, 0, 0, 0, 0], 5));
    for bad in 1..TALLY.len() {
        let mut counts = [5, 0, 0, 0, 0, 0, 0, 0];
        counts[bad] = 1;
        assert!(!all_passed(&counts, 5), "{}", TALLY[bad]);
    }
}

#[test]
fn every_error_says_what_is_wrong() {
    // Catches: an error whose words do not name the program, the file, the call, the package, the
    // line or the number of passes wanted.
    let cases = [
        (
            Error::Start {
                program: PathBuf::from("/x/buck2"),
                why: "No such file or directory (os error 2)".to_owned(),
            },
            "cannot run \"/x/buck2\": No such file or directory (os error 2)",
        ),
        (
            Error::File {
                path: "dist/k.deb".to_owned(),
                why: "denied".to_owned(),
            },
            "dist/k.deb: denied",
        ),
        (
            Error::Sums {
                path: "sums/SHA256SUMS".to_owned(),
                problems: vec!["line 1: a".to_owned(), "line 2: b".to_owned()],
            },
            "sums/SHA256SUMS is not a SHA256SUMS file: line 1: a; line 2: b",
        ),
        (
            Error::NotListed {
                name: "k.deb".to_owned(),
                why: "it has no line".to_owned(),
            },
            "k.deb is not the file the run's SHA256SUMS lists: it has no line",
        ),
        (
            Error::Pattern("//a:b".to_owned()),
            "--blackbox \"//a:b\" is not a package `//<dir>:`",
        ),
        (
            Error::Buck2("test -c x //a:b".to_owned()),
            "`buck2 test -c x //a:b` ended with a failure status",
        ),
        (
            Error::NoWorkers,
            "buildrules_re.linux_x86_64_properties is empty: `farm-config` wrote no worker \
             properties, so buck2 has no farm to run the gate on",
        ),
        (
            Error::NoTests("//a:".to_owned()),
            "//a: holds no `blackbox_test`: the gate would run nothing",
        ),
        (
            Error::NoSummary("build".to_owned()),
            "`buck2 build` printed no summary line (`Commands: N (cached: N, remote: N, local: N)`)",
        ),
        (
            Error::Local("Commands: 2 (cached: 0, remote: 0, local: 2)".to_owned()),
            "`Commands: 2 (cached: 0, remote: 0, local: 2)`: actions ran on this machine, not on \
             the farm (local must be 0)",
        ),
        (
            Error::NoTally,
            "`buck2 test` printed no `Tests finished:` line",
        ),
        (
            Error::Tally {
                tally: "Tests finished: Pass 4. Fail 1".to_owned(),
                want: 5,
            },
            "`Tests finished: Pass 4. Fail 1`: not 5 passes and nothing else",
        ),
    ];
    for (error, words) in cases {
        assert_eq!(error.to_string(), words);
    }
}
