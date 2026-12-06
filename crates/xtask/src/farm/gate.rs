//! `farm-gate --buck2 <path> --deb <file> --sums <file> --build <label>... --blackbox <//dir:>`:
//! the release gate on the build farm (`.github/workflows/blackbox.yml`, a stage of the pipeline),
//! one command. The release follows the pipeline's success, so a red gate is no release. In this
//! order:
//!
//! 1. The `.deb` must be the file the pipeline run's SHA256SUMS lists under its name, with that
//!    digest: the gate tests the bytes the release will publish, and no other.
//! 2. `buck2 audit config buildrules_re.linux_x86_64_properties --style json` must give the key a
//!    value that is not blank, as for `farm-build` ([`super::has_value`]): with none, buck2 has no
//!    farm to run on.
//! 3. The `.deb` is copied to `<dir>/candidate/kbf.deb`, where the package `<dir>` of `--blackbox`
//!    takes it from with `-c blackbox.kbf_deb=candidate/kbf.deb` ([`CONFIG`], every buck2 call
//!    below is given it): its black-box tests then run that file, not their pinned release.
//! 4. `buck2 uquery "kind('_blackbox_test', //<dir>:)"`: the black-box tests of the package, every
//!    one of them, so a contract added there joins the gate with no change here. None is a
//!    failure: a gate that runs nothing passes nothing.
//! 5. `buck2 build <each --build label>`: the contract tests that buildrules runs as a build action
//!    (a test target's `.passed` marker exists only if every test of it passed). Red is red, and
//!    the summary line must say `local: 0`.
//! 6. `buck2 test <the black-box tests>`: each test runs as a farm job (a `blackbox_test` runs
//!    nowhere else). The status must be success, the summary line `local: 0`, and the line
//!    `Tests finished:` must count exactly one pass per test and nothing else: no failure, time-out,
//!    fatal, skip, omission, infrastructure failure or build failure. buck2 says `NO TESTS RAN`
//!    and exits 0 for a target that holds no test; that is a failure here.
//!
//! What buck2 prints on its standard error is written to the log as it comes. Whatever happened,
//! the verb then runs `buck2 kill`, so no daemon outlives the job. It has no flag that skips a step
//! or lets a red result through.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::fetch::Sha256;
use crate::sums;

use super::{PROPERTIES_KEY, has_value, summary, tee};

/// The buckconfig that hands the copied `.deb` to the package's tests (crates/kbf-blackbox/BUCK).
pub const CONFIG: &str = "blackbox.kbf_deb=candidate/kbf.deb";

/// The directory the `.deb` is copied to, below the package's directory, and its name there: the
/// path [`CONFIG`] names.
pub const CANDIDATE: (&str, &str) = ("candidate", "kbf.deb");

/// The rule of a black-box test (buildrules' rules/blackbox), as `uquery`'s `kind()` matches it.
pub const KIND: &str = "_blackbox_test";

/// The flags of the verb.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The buck2 program.
    #[arg(long)]
    pub buck2: PathBuf,
    /// The kbf `.deb` the release will publish, from the pipeline run's artifacts.
    #[arg(long)]
    pub deb: PathBuf,
    /// The pipeline run's SHA256SUMS, which must list the `.deb` under its file name.
    #[arg(long)]
    pub sums: PathBuf,
    /// A contract test buildrules runs as a build action; given once for each.
    #[arg(long, required = true)]
    pub build: Vec<String>,
    /// The package of the black-box tests, `//<dir>:`; every `blackbox_test` of it runs.
    #[arg(long)]
    pub blackbox: String,
}

/// Why the gate failed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A program could not be started, or waited for.
    #[error("cannot run {program:?}: {why}")]
    Start {
        /// The program that was to run.
        program: PathBuf,
        /// The system's reason.
        why: String,
    },
    /// A file could not be read, written or copied.
    #[error("{path}: {why}")]
    File {
        /// The file.
        path: String,
        /// The system's reason.
        why: String,
    },
    /// The sums file is not a sums file.
    #[error("{path} is not a SHA256SUMS file: {}", .problems.join("; "))]
    Sums {
        /// The file.
        path: String,
        /// What is wrong with it, a line each.
        problems: Vec<String>,
    },
    /// The `.deb` is not listed in the sums, or not with its digest.
    #[error("{name} is not the file the run's SHA256SUMS lists: {why}")]
    NotListed {
        /// The `.deb`'s file name.
        name: String,
        /// Not listed, or the digests.
        why: String,
    },
    /// `--blackbox` is not a package pattern `//<dir>:`.
    #[error("--blackbox {0:?} is not a package `//<dir>:`")]
    Pattern(String),
    /// A buck2 call ended with a failure status; the call, its words joined by spaces, is the
    /// payload.
    #[error("`buck2 {0}` ended with a failure status")]
    Buck2(String),
    /// The audit gave the worker property set no value, or a blank one.
    #[error(
        "buildrules_re.linux_x86_64_properties is empty: `farm-config` wrote no worker \
         properties, so buck2 has no farm to run the gate on"
    )]
    NoWorkers,
    /// The package holds no black-box test.
    #[error("{0} holds no `blackbox_test`: the gate would run nothing")]
    NoTests(String),
    /// A call printed no readable summary line.
    #[error("`buck2 {0}` printed no summary line (`Commands: N (cached: N, remote: N, local: N)`)")]
    NoSummary(String),
    /// A call's summary line says an action ran on this machine; the line is the payload.
    #[error("`{0}`: actions ran on this machine, not on the farm (local must be 0)")]
    Local(String),
    /// The test run printed no `Tests finished:` line.
    #[error("`buck2 test` printed no `Tests finished:` line")]
    NoTally,
    /// The test run did not pass every test, exactly once each; the tally is the payload.
    #[error("`{tally}`: not {want} passes and nothing else")]
    Tally {
        /// The `Tests finished:` line, without colours.
        tally: String,
        /// The number of black-box tests.
        want: usize,
    },
}

/// The verb: the summary lines of the build and of the tests, with buck2's log on standard error.
///
/// # Errors
/// [`Error`], as [`gate`].
pub fn run(args: &Args) -> Result<Vec<String>, Error> {
    gate(args, Path::new("."), &mut std::io::stderr())
}

/// The gate, run from the repository `root` (where buck2 is run and the package's directory is),
/// buck2's standard error written to `log` as it comes; buck2's daemon is stopped after.
///
/// # Errors
/// The `.deb` is not the listed one, buck2 cannot be started or names no worker property set,
/// the package holds no black-box test, a buck2 call fails, prints no summary or ran an action
/// on this machine, or the tests did not all pass.
pub fn gate(args: &Args, root: &Path, log: &mut dyn Write) -> Result<Vec<String>, Error> {
    let result = checks_and_runs(args, root, log);
    // The daemon outlives the command: stop it however the gate ended.
    let _ = Command::new(&args.buck2)
        .arg("kill")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    result
}

/// The error for a file that could not be used.
fn file_error(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.display().to_string();
    move |e| Error::File {
        path,
        why: e.to_string(),
    }
}

/// The error for a program that could not be started or waited for.
fn start_error(program: &Path) -> impl FnOnce(std::io::Error) -> Error {
    move |e| Error::Start {
        program: program.to_owned(),
        why: e.to_string(),
    }
}

/// Holds the `.deb` at `deb` to the line of the sums file at `sums` that names its file name.
///
/// # Errors
/// Either file cannot be read, the sums file is not one, or it does not list the `.deb` with its
/// digest.
pub fn listed(deb: &Path, sums: &Path) -> Result<(), Error> {
    let text = std::fs::read_to_string(sums).map_err(file_error(sums))?;
    let lines = sums::parse(&text).map_err(|problems| Error::Sums {
        path: sums.display().to_string(),
        problems,
    })?;
    let name = deb
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let line = lines
        .iter()
        .find(|l| l.name == name)
        .ok_or_else(|| Error::NotListed {
            name: name.clone(),
            why: "it has no line".to_owned(),
        })?;
    let have = Sha256::of(&std::fs::read(deb).map_err(file_error(deb))?);
    if have != line.sha256 {
        return Err(Error::NotListed {
            name,
            why: format!("its sha256 is {have}, the line's {}", line.sha256),
        });
    }
    Ok(())
}

/// The directory of the package pattern `//<dir>:`, or `None` for another form (a target, a
/// recursive pattern, another cell, an empty, absolute or `..` path).
pub fn package_dir(pattern: &str) -> Option<&str> {
    let dir = pattern.strip_prefix("//")?.strip_suffix(':')?;
    let fine = !dir.contains(':')
        && dir
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".." | "..."));
    fine.then_some(dir)
}

/// The labels `uquery` printed, one a line, without blank lines and buck2's timestamped notes.
pub fn labels(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.contains("//") && !l.starts_with('['))
        .map(str::to_owned)
        .collect()
}

/// `text` without its ANSI colour sequences (`ESC [ ... m`).
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // A sequence ends at its first letter; one that never ends drops the rest.
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The counts of a `Tests finished:` line, by name, in the order buck2 prints them.
pub const TALLY: [&str; 8] = [
    "Pass",
    "Fail",
    "Timeout",
    "Fatal",
    "Skip",
    "Omit",
    "Infra Failure",
    "Build failure",
];

/// The last `Tests finished:` line of `log` without colours, and its counts in [`TALLY`] order;
/// `None` when there is none, or the last one does not give every count as a number.
pub fn tally(log: &str) -> Option<(String, [u64; 8])> {
    const HEAD: &str = "Tests finished:";
    let line = plain(log)
        .lines()
        .rev()
        .find_map(|l| l.find(HEAD).map(|at| l[at..].trim().to_owned()))?;
    let mut counts = [0; 8];
    let body = &line[HEAD.len()..];
    let fields: Vec<&str> = body
        .split('.')
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .collect();
    if fields.len() != TALLY.len() {
        return None;
    }
    for ((count, name), field) in counts.iter_mut().zip(TALLY).zip(fields) {
        *count = field.strip_prefix(name)?.trim().parse().ok()?;
    }
    Some((line, counts))
}

/// Whether `counts` is exactly `want` passes and nothing else.
pub fn all_passed(counts: &[u64; 8], want: usize) -> bool {
    counts[0] == want as u64 && counts[1..].iter().all(|c| *c == 0)
}

/// `buck2 <args>` from `root`, its standard error written to `log` as it comes: whether it
/// succeeded, and that standard error.
fn logged(
    buck2: &Path,
    root: &Path,
    args: &[String],
    log: &mut dyn Write,
) -> Result<(bool, String), Error> {
    let mut child = Command::new(buck2)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(start_error(buck2))?;
    let text = child
        .stderr
        .take()
        .map(|stderr| tee(stderr, log))
        .unwrap_or_default();
    let status = child.wait().map_err(start_error(buck2))?;
    Ok((
        status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    ))
}

/// `buck2 <args>`, as [`logged`], with its status as a failure: its standard error.
fn passed(
    buck2: &Path,
    root: &Path,
    args: &[String],
    log: &mut dyn Write,
) -> Result<String, Error> {
    match logged(buck2, root, args, log)? {
        (true, text) => Ok(text),
        (false, _) => Err(failed(args)),
    }
}

/// The failure of the buck2 call `args`.
fn failed(args: &[String]) -> Error {
    Error::Buck2(args.join(" "))
}

/// The summary line of `text`, the log of `buck2 <verb>`, which must say `local: 0`.
fn farm_only(verb: &str, text: &str) -> Result<String, Error> {
    let (line, local) = summary(text).ok_or_else(|| Error::NoSummary(verb.to_owned()))?;
    if local != 0 {
        return Err(Error::Local(line.to_owned()));
    }
    Ok(line.to_owned())
}

/// The steps, without the daemon's stop.
fn checks_and_runs(args: &Args, root: &Path, log: &mut dyn Write) -> Result<Vec<String>, Error> {
    listed(&args.deb, &args.sums)?;
    let dir = package_dir(&args.blackbox).ok_or_else(|| Error::Pattern(args.blackbox.clone()))?;
    let buck2 = args.buck2.as_path();
    let audit: Vec<String> = ["audit", "config", PROPERTIES_KEY, "--style", "json"]
        .map(str::to_owned)
        .to_vec();
    let properties = query(buck2, root, &audit)?;
    if !has_value(&properties) {
        return Err(Error::NoWorkers);
    }
    let place = root.join(dir).join(CANDIDATE.0);
    std::fs::create_dir_all(&place).map_err(file_error(&place))?;
    let candidate = place.join(CANDIDATE.1);
    std::fs::copy(&args.deb, &candidate).map_err(file_error(&candidate))?;
    let config = ["-c".to_owned(), CONFIG.to_owned()];
    let kind = [
        "uquery".to_owned(),
        config[0].clone(),
        config[1].clone(),
        format!("kind('{KIND}', {})", args.blackbox),
    ];
    let tests = labels(&query(buck2, root, &kind)?);
    if tests.is_empty() {
        return Err(Error::NoTests(args.blackbox.clone()));
    }
    let build: Vec<String> = ["build".to_owned()]
        .into_iter()
        .chain(config.iter().cloned())
        .chain(args.build.iter().cloned())
        .collect();
    let built = farm_only("build", &passed(buck2, root, &build, log)?)?;
    let test: Vec<String> = ["test".to_owned()]
        .into_iter()
        .chain(config.iter().cloned())
        .chain(tests.iter().cloned())
        .collect();
    let (succeeded, text) = logged(buck2, root, &test, log)?;
    // A red test run ends with a failure status: its tally says which tests, so it comes first.
    let (line, counts) = tally(&text).ok_or(Error::NoTally)?;
    if !all_passed(&counts, tests.len()) {
        return Err(Error::Tally {
            tally: line,
            want: tests.len(),
        });
    }
    if !succeeded {
        return Err(failed(&test));
    }
    let tested = farm_only("test", &text)?;
    Ok(vec![built, tested, line])
}

/// `buck2 <args>` from `root`, its standard error not logged: its standard output, or the call's
/// failure.
fn query(buck2: &Path, root: &Path, args: &[String]) -> Result<String, Error> {
    let out = Command::new(buck2)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(start_error(buck2))?;
    if !out.status.success() {
        return Err(failed(args));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests;
