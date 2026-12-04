//! The driver: what `kbf-blackbox` does with its command line. It finds the `kbf` under test,
//! the Postgres server, SeaweedFS and the cases to run, runs each case, prints `PASS <case>` or
//! `FAIL <case>: <why>` for each, and exits 0 when every case passed, 1 when one failed, and 2
//! when the cases could not be run at all.
//!
//! On the farm the driver is run as buildrules' `blackbox_test` runs one: with the root the
//! packages were put onto as its one argument, from a directory that also holds `pg_run` and a
//! Postgres tree (`postgres`), SeaweedFS's release archive (`seaweedfs.tar.gz`) and the list of
//! its cases (`cases`). With no Postgres server named, it runs itself again under `pg_run`, which
//! starts a private server for the run. `pg_run` hands its program the server's URL only in an
//! environment variable, the one the driver names to it ([`URL_ENV`]); the driver it runs is told
//! so by `--from-pg-run`, and reads that variable and no other. Run by hand, the server is the
//! `--postgres-url` flag's.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Parser;

use crate::fail::{Ctx as _, Fail, Outcome};
use crate::postgres::Server;
use crate::rig::Setup;

/// The variable the driver tells `pg_run` to name the server in, when it runs itself under it.
const URL_ENV: &str = "KBF_BLACKBOX_POSTGRES_URL";

/// What the driver's command line says.
#[derive(Debug, Parser)]
#[command(
    name = "kbf-blackbox",
    about = "Runs the black-box contract cases of `kbf frontend` against the binary under test"
)]
pub struct Cli {
    /// A case to run (again for more); none: the `cases` file beside the driver, else every case.
    #[arg(long = "case", value_name = "NAME")]
    pub cases: Vec<String>,
    /// The `kbf` binary under test; default: `<ROOT>/usr/bin/kbf`.
    #[arg(long, value_name = "PATH")]
    pub kbf: Option<PathBuf>,
    /// The Postgres server, by the URL of a database on it.
    #[arg(long, value_name = "URL", conflicts_with = "from_pg_run")]
    pub postgres_url: Option<String>,
    /// Set only by the driver itself, on the command line it gives `pg_run`: the server is the
    /// one `pg_run` started, named in [`URL_ENV`].
    #[arg(long, hide = true)]
    pub from_pg_run: bool,
    /// SeaweedFS's release archive; default: `seaweedfs.tar.gz` beside the driver, if it is there.
    #[arg(long, value_name = "PATH")]
    pub seaweedfs: Option<PathBuf>,
    /// The directory the cases make theirs in; default: a new one in the system's temporary
    /// directory.
    #[arg(long, value_name = "DIR")]
    pub scratch: Option<PathBuf>,
    /// The root the packages were put onto.
    #[arg(value_name = "ROOT")]
    pub root: Option<PathBuf>,
}

/// Runs the driver with the command line `args` (the program's name first), the directory of
/// its own binary `beside`, and its report written to `out`; gives the exit code.
pub fn drive(args: &[String], beside: &Path, out: &mut impl Write) -> u8 {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = writeln!(out, "{e}");
            return u8::try_from(e.exit_code()).unwrap_or(2);
        }
    };
    let pg_run = beside.join("pg_run");
    let named = cli.postgres_url.is_some() || cli.from_pg_run;
    if !named && pg_run.exists() {
        return under_pg_run(&pg_run, beside, args, out);
    }
    let planned = plan(cli, beside);
    let (setup, cases) = match planned {
        Ok(planned) => planned,
        Err(why) => {
            let _ = writeln!(out, "kbf-blackbox: {why}");
            return 2;
        }
    };
    let _ = writeln!(
        out,
        "kbf-blackbox: {} (commit {}), cases: {}",
        setup.kbf.display(),
        setup.commit,
        cases.join(" ")
    );
    let runtime = tokio::runtime::Runtime::new();
    let passed = runtime
        .ctx("a runtime")
        .map(|runtime| runtime.block_on(run_all(&setup, &cases, out)));
    u8::from(passed != Ok(true))
}

/// Runs the driver again, its command line as it was, under `pg_run`, which starts a private
/// Postgres server from the tree beside the driver and names it in [`URL_ENV`]; gives its exit
/// code.
fn under_pg_run(pg_run: &Path, beside: &Path, args: &[String], out: &mut impl Write) -> u8 {
    let mut command = Command::new(pg_run);
    command
        .arg("--prefix")
        .arg(beside.join("postgres"))
        .arg("--url-env")
        .arg(URL_ENV)
        .arg("--")
        .args(args.iter().take(1))
        .arg("--from-pg-run")
        .args(args.iter().skip(1));
    let _ = out.flush();
    let status = command.status();
    let code = status.ctx("run pg_run").map(|s| s.code());
    let _ = writeln!(out, "kbf-blackbox: under pg_run: {code:?}");
    code.ok()
        .flatten()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1)
}

/// The setup and the cases the command line asks for.
fn plan(cli: Cli, beside: &Path) -> Outcome<(Setup, Vec<String>)> {
    let url = postgres_url(cli.postgres_url, cli.from_pg_run)?;
    let root = cli.root.unwrap_or_else(|| PathBuf::from("/"));
    let kbf = cli.kbf.unwrap_or_else(|| root.join("usr/bin/kbf"));
    let cases = chosen(cli.cases, beside)?;
    let scratch = cli.scratch.unwrap_or_else(|| {
        let mut dir = std::env::temp_dir();
        dir.push(format!("kbf-blackbox-{}", std::process::id()));
        dir
    });
    std::fs::create_dir_all(&scratch).ctx(&format!("make {}", scratch.display()))?;
    let archive = cli
        .seaweedfs
        .or_else(|| Some(beside.join("seaweedfs.tar.gz")).filter(|a| a.exists()));
    let weed = archive
        .map(|a| crate::seaweed::unpack(&a, &scratch))
        .transpose()?;
    let commit = commit_of(&kbf)?;
    let setup = Setup {
        kbf,
        commit,
        postgres: Server::new(&url),
        weed,
        scratch,
    };
    Ok((setup, cases))
}

/// The server's URL: the flag's, or, under `pg_run`, the one it handed over in [`URL_ENV`].
fn postgres_url(url: Option<String>, from_pg_run: bool) -> Outcome<String> {
    let handed = from_pg_run.then(|| std::env::var(URL_ENV).ctx(&format!("pg_run's {URL_ENV}")));
    url.map(Ok::<String, Fail>)
        .or(handed)
        .ctx("no Postgres server: give --postgres-url, or run the driver beside pg_run")?
}

/// The cases to run: those named, else those the `cases` file beside the driver lists, else
/// every case; each must be a case.
fn chosen(named: Vec<String>, beside: &Path) -> Outcome<Vec<String>> {
    let listed = std::fs::read_to_string(beside.join("cases")).ok();
    let from_file = listed.map(|text| text.split_whitespace().map(str::to_owned).collect());
    let cases: Vec<String> = Some(named)
        .filter(|n| !n.is_empty())
        .or(from_file)
        .unwrap_or_else(|| crate::cases::ALL.iter().map(|c| (*c).to_owned()).collect());
    let unknown: Vec<&String> = cases
        .iter()
        .filter(|c| !crate::cases::ALL.contains(&c.as_str()))
        .collect();
    crate::fail::check(
        unknown.is_empty(),
        format!(
            "no case {unknown:?}; the cases are {}",
            crate::cases::ALL.join(", ")
        ),
    )?;
    Ok(cases)
}

/// The full commit of the binary `kbf`, from `kbf --version --json`.
fn commit_of(kbf: &Path) -> Outcome<String> {
    let output = Command::new(kbf)
        .args(["--version", "--json"])
        .output()
        .ctx(&format!("run {} --version --json", kbf.display()))?;
    let said: serde_json::Value = serde_json::from_slice(&output.stdout)
        .ctx(&format!("{} --version --json", kbf.display()))?;
    said["commit_full"]
        .as_str()
        .map(str::to_owned)
        .ctx(&format!(
            "{} --version --json gives no commit_full",
            kbf.display()
        ))
}

/// Runs `cases` in turn and reports each; whether all passed.
pub async fn run_all(setup: &Setup, cases: &[String], out: &mut impl Write) -> bool {
    let mut failed = 0;
    for case in cases {
        let _ = writeln!(out, "CASE {case}");
        let _ = out.flush();
        let outcome = crate::cases::run(case, setup).await;
        let line = report(case, &outcome);
        failed += usize::from(outcome.is_err());
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "kbf-blackbox: {} of {} passed",
        cases.len() - failed,
        cases.len()
    );
    failed == 0
}

/// The line that reports a case.
fn report(case: &str, outcome: &Outcome) -> String {
    outcome
        .as_ref()
        .map(|()| format!("PASS {case}"))
        .unwrap_or_else(|why: &Fail| format!("FAIL {case}: {why}"))
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
