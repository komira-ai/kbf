//! What `.github/workflows/blackbox.yml`, the release gate on the build farm, must keep. The
//! pipeline's job `blackbox` calls it (`needs: [artifacts]`) and `passed` needs that job (the
//! stage rules of `mod.rs`); this module holds the called file to a gate that cannot be skipped:
//!
//! - **One job, push to main.** Its one job [`JOB`] has exactly the pipeline's push-to-main `if:`
//!   ([`super::SIGNING_IF`], the one spelling under which the workflow lint lets a job hold
//!   `id-token: write`), and exactly the scopes `contents: read` and `id-token: write`: the token
//!   is for the farm's Tailscale join, which signs nothing.
//! - **The run's own files.** It downloads the artifact `assets-linux-x86_64` into `dist` and
//!   `sha256sums` into `sums`, with no `run-id` (the run it is a stage of), and builds no `kbf`.
//! - **On the farm, or red.** Exactly one step joins the farm's network (`tailscale/github-action`),
//!   then a step runs `cargo xtask farm-config`, then the last step runs exactly [`COMMAND`], which
//!   holds the `.deb` to the run's SHA256SUMS, builds the executor's contract tests and runs every
//!   `blackbox_test` of the frontend's package on the farm with that `.deb`
//!   (crates/xtask/src/farm/gate.rs). None of the downloads, the join, the config or the gate
//!   has an `if:` or a `continue-on-error`: a gate step that can be skipped is a gate that can
//!   pass without running.
//! - **No way around it.** The file names no status function or key that lets the job pass after a
//!   red step (`always()`, `failure()`, `cancelled()`, `continue-on-error`), no input (a called
//!   workflow's `inputs` would be a switch), and no secret.

use super::workflows::{self, Step};
use super::{CONTINUING, SIGNING_IF, code, input};

/// The file, in `.github/workflows`.
pub const FILE: &str = "blackbox.yml";

/// Its one job.
pub const JOB: &str = "blackbox";

/// The command of the gate step: the `.deb` of the run, its SHA256SUMS, the executor's contract
/// tests (a build action on the farm) and the frontend's black-box package (every `blackbox_test`
/// of it, by `buck2 test` on the farm).
pub const COMMAND: &str = "cargo xtask farm-gate --buck2 \"$RUNNER_TEMP/bin/buck2\" --deb \"dist/kbf-$GITHUB_SHA-linux-x86_64.deb\" --sums sums/SHA256SUMS --build //crates/kbf-executor-contract:test --blackbox //crates/kbf-blackbox:";

/// The step that joins the farm's network.
const JOIN: &str = "tailscale/github-action@";

/// The step that writes the farm's buckconfig.
const CONFIG: &str = "cargo xtask farm-config ";

/// The scopes of [`JOB`].
const SCOPES: [&str; 2] = ["contents: read", "id-token: write"];

/// The position of the first step `matches` finds, reported as missing when there is none or
/// when it is conditional (`what` names it).
fn unconditional(
    steps: &[Step],
    what: &str,
    matches: impl Fn(&Step) -> bool,
    out: &mut Vec<String>,
) -> Option<usize> {
    let Some(at) = steps.iter().position(matches) else {
        out.push(format!("the job `{JOB}` of {FILE} has no step that {what}"));
        return None;
    };
    if steps[at].conditional {
        out.push(format!(
            "the step of `{JOB}` of {FILE} that {what} has an `if:` or a `continue-on-error`: the gate could pass without it"
        ));
    }
    Some(at)
}

/// What differs between `text`, the file [`FILE`], and the rules above.
pub fn rules(text: &str, out: &mut Vec<String>) -> Result<(), String> {
    let jobs = workflows::job_names(text)?;
    if jobs != [JOB] {
        out.push(format!("{FILE} has the jobs {jobs:?}, not [{JOB:?}] alone"));
        return Ok(());
    }
    let condition = workflows::job_condition(text, JOB)?;
    if condition.as_deref() != Some(SIGNING_IF) {
        out.push(format!(
            "the job `{JOB}` of {FILE} has `if: {}`, not exactly `{SIGNING_IF}`: it joins the farm with the run's OIDC token, which only a push to main may hold",
            condition.as_deref().unwrap_or("(none)")
        ));
    }
    let mut scopes: Vec<String> = workflows::job_permission_levels(text, JOB)?
        .iter()
        .map(|(s, l)| format!("{s}: {l}"))
        .collect();
    scopes.sort();
    if scopes != SCOPES {
        out.push(format!(
            "the job `{JOB}` of {FILE} grants {scopes:?}, not exactly {SCOPES:?}"
        ));
    }
    let code = code(text);
    for word in CONTINUING
        .iter()
        .chain(&["run-id", "inputs", "secrets.", "github-token"])
    {
        if code.contains(word) {
            out.push(format!(
                "{FILE} names `{word}`: the gate must run on this run's files, every time, and red must stay red"
            ));
        }
    }
    let steps = workflows::job_steps(text, JOB)?;
    for s in &steps {
        let run = s.run.as_deref().unwrap_or_default();
        if run.starts_with("cargo build") && run.contains("kbf-cli") {
            out.push(format!(
                "the job `{JOB}` of {FILE} builds `kbf`: the gate tests the .deb of this run"
            ));
        }
    }
    let download = |name: &'static str, path: &'static str| {
        move |s: &Step| {
            s.uses
                .as_deref()
                .is_some_and(|u| u.starts_with("actions/download-artifact@"))
                && input(s, "name") == Some(name)
                && input(s, "path") == Some(path)
        }
    };
    let assets = unconditional(
        &steps,
        "downloads `assets-linux-x86_64` into `dist`",
        download("assets-linux-x86_64", "dist"),
        out,
    );
    let sums = unconditional(
        &steps,
        "downloads `sha256sums` into `sums`",
        download("sha256sums", "sums"),
        out,
    );
    let joins = steps
        .iter()
        .filter(|s| s.uses.as_deref().is_some_and(|u| u.starts_with(JOIN)))
        .count();
    if joins != 1 {
        out.push(format!(
            "the job `{JOB}` of {FILE} has {joins} steps that use tailscale/github-action, not one"
        ));
    }
    let join = unconditional(
        &steps,
        "joins the farm's network",
        |s| s.uses.as_deref().is_some_and(|u| u.starts_with(JOIN)),
        out,
    );
    let config = unconditional(
        &steps,
        "runs `cargo xtask farm-config`",
        |s| s.run.as_deref().is_some_and(|r| r.starts_with(CONFIG)),
        out,
    );
    let gate = unconditional(
        &steps,
        "runs the gate",
        |s| s.run.as_deref() == Some(COMMAND),
        out,
    );
    if gate.is_some() && gate != Some(steps.len() - 1) {
        out.push(format!(
            "the gate is not the last step of `{JOB}` of {FILE}: a later step could turn its result"
        ));
    }
    if let (Some(a), Some(s), Some(j), Some(c), Some(g)) = (assets, sums, join, config, gate)
        && !(j < c && c < g && a < g && s < g)
    {
        out.push(format!(
            "the job `{JOB}` of {FILE} does not download the run's files, join the farm's network and write its buckconfig before it runs the gate"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
