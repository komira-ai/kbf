//! Tests of the release gate's rules: each changes one thing in the real `pipeline.yml` or
//! `blackbox.yml` (the real files are the control, in `the_real_pipeline_meets_every_rule`) and
//! names the rule it holds.

use super::super::tests::{plant, red};
use super::*;

/// The gate step as the real file has it: quoted, since the command ends in `:`.
fn gate_step() -> String {
    format!("        run: '{COMMAND}'\n")
}

#[test]
fn the_gate_is_a_stage_the_release_waits_for() {
    // Catches: a pipeline whose closing job does not wait for the gate (the release would follow
    // a red or still-running black-box suite), a gate that waits for the signing or for nothing
    // (it would run before the .deb exists), a gate that calls another file, or no gate at all.
    red(
        &plant(
            "pipeline.yml",
            "    needs: [ci, artifacts, artifacts-sign, smoke, blackbox]\n",
            "    needs: [ci, artifacts, artifacts-sign, smoke]\n",
        ),
        "the job `passed` needs [\"ci\", \"artifacts\", \"artifacts-sign\", \"smoke\"], not [\"ci\", \"artifacts\", \"artifacts-sign\", \"smoke\", \"blackbox\"]",
    );
    red(
        &plant(
            "pipeline.yml",
            "  blackbox:\n    needs: [artifacts]\n",
            "  blackbox:\n    needs: [artifacts-sign]\n",
        ),
        "the job `blackbox` needs [\"artifacts-sign\"], not [\"artifacts\"]",
    );
    red(
        &plant(
            "pipeline.yml",
            "  blackbox:\n    needs: [artifacts]\n",
            "  blackbox:\n",
        ),
        "the job `blackbox` needs [], not [\"artifacts\"]",
    );
    red(
        &plant(
            "pipeline.yml",
            "uses: ./.github/workflows/blackbox.yml",
            "uses: ./.github/workflows/smoke.yml",
        ),
        "the job `blackbox` calls Some(\"./.github/workflows/smoke.yml\"), not `./.github/workflows/blackbox.yml`",
    );
    red(
        &plant("pipeline.yml", "  blackbox:\n", "  blackbox-renamed:\n"),
        "no job `blackbox`",
    );
}

#[test]
fn the_gate_call_runs_for_a_push_to_main_with_the_farm_token_alone() {
    // Catches: a gate call that can be skipped by its own condition, one whose condition is not
    // the push to main (the OIDC token would be held elsewhere), and one granted less (GitHub
    // would refuse the run at startup) or more than `contents: read` and `id-token: write`.
    red(
        &plant(
            "pipeline.yml",
            "  blackbox:\n    needs: [artifacts]\n    if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}\n",
            "  blackbox:\n    needs: [artifacts]\n",
        ),
        "the job `blackbox` has `if: (none)`, not exactly",
    );
    red(
        &plant(
            "pipeline.yml",
            "  blackbox:\n    needs: [artifacts]\n    if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}\n",
            "  blackbox:\n    needs: [artifacts]\n    if: ${{ vars.FARM_ADDRESS != '' }}\n",
        ),
        "the job `blackbox` has `if: ${{ vars.FARM_ADDRESS != '' }}`",
    );
    let found = plant(
        "pipeline.yml",
        "    uses: ./.github/workflows/blackbox.yml\n    permissions:\n      contents: read\n      id-token: write\n",
        "    uses: ./.github/workflows/blackbox.yml\n    permissions:\n      contents: read\n",
    );
    red(
        &found,
        "the job `blackbox` grants the scopes [\"contents: read\"], not exactly",
    );
    red(
        &found,
        "the job `blackbox` of blackbox.yml asks for `id-token: write`, but the job `pipeline.yml#blackbox` that calls it grants `id-token: none`",
    );
    red(
        &plant(
            "pipeline.yml",
            "    uses: ./.github/workflows/blackbox.yml\n    permissions:\n      contents: read\n      id-token: write\n",
            "    uses: ./.github/workflows/blackbox.yml\n    permissions:\n      contents: read\n      id-token: write\n      attestations: write\n",
        ),
        "the job `blackbox` grants the scopes",
    );
    red(
        &plant(
            "pipeline.yml",
            "    uses: ./.github/workflows/blackbox.yml\n",
            "    uses: ./.github/workflows/blackbox.yml\n    secrets: inherit\n",
        ),
        "the job `blackbox` passes `secrets:` to its workflow",
    );
}

#[test]
fn the_gate_workflow_is_called_once_and_started_by_nothing_else() {
    // Catches: the gate given a trigger of its own (a pull request would hold the farm token, a
    // push would run it beside the pipeline), losing its `workflow_call`, or called by a second
    // job, where its result would gate nothing.
    red(
        &plant(
            "blackbox.yml",
            "on:\n  workflow_call:\n",
            "on:\n  workflow_call:\n  pull_request:\n",
        ),
        "blackbox.yml runs on `pull_request`",
    );
    red(
        &plant("blackbox.yml", "on:\n  workflow_call:\n", "on:\n  push:\n"),
        "blackbox.yml has no `workflow_call` trigger",
    );
    red(
        &plant(
            "suites.yml",
            "jobs:\n",
            "jobs:\n  gate-again:\n    uses: ./.github/workflows/blackbox.yml\n    permissions:\n      contents: read\n      id-token: write\n",
        ),
        "blackbox.yml is called by [\"pipeline.yml#blackbox\", \"suites.yml#gate-again\"], not by [\"pipeline.yml#blackbox\"] alone",
    );
}

#[test]
fn the_gate_job_runs_for_a_push_to_main_with_the_farm_token_alone() {
    // Catches: a second job (whose result the stage would carry without this lint's rules), a
    // job condition that is not the push to main, or scopes beyond `contents: read` and
    // `id-token: write`.
    red(
        &plant(
            "blackbox.yml",
            "jobs:\n  blackbox:\n",
            "jobs:\n  other:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: echo\n  blackbox:\n",
        ),
        "blackbox.yml has the jobs [\"other\", \"blackbox\"], not [\"blackbox\"] alone",
    );
    red(
        &plant(
            "blackbox.yml",
            "  blackbox:\n    if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}\n",
            "  blackbox:\n    if: ${{ github.event_name == 'push' }}\n",
        ),
        "the job `blackbox` of blackbox.yml has `if: ${{ github.event_name == 'push' }}`, not exactly",
    );
    red(
        &plant(
            "blackbox.yml",
            "      contents: read\n",
            "      contents: read\n      actions: read\n",
        ),
        "the job `blackbox` of blackbox.yml grants [\"actions: read\", \"contents: read\", \"id-token: write\"], not exactly",
    );
}

#[test]
fn nothing_lets_the_gate_pass_without_running_or_after_a_red_run() {
    // Catches: a gate step, a download, the join or the config skipped by an `if:` or let through
    // red by `continue-on-error`, a status function or a run id that would let the job pass on
    // another run's files, and an input or secret that could switch the gate off.
    for (from, to, words) in [
        (
            gate_step(),
            format!("        continue-on-error: true\n{}", gate_step()),
            "the step of `blackbox` of blackbox.yml that runs the gate has an `if:` or a `continue-on-error`",
        ),
        (
            gate_step(),
            format!(
                "        if: ${{{{ vars.FARM_ADDRESS != '' }}}}\n{}",
                gate_step()
            ),
            "the step of `blackbox` of blackbox.yml that runs the gate has an `if:`",
        ),
        (
            "        uses: tailscale/github-action@".to_owned(),
            "        if: ${{ vars.TS_CLIENT_ID != '' }}\n        uses: tailscale/github-action@"
                .to_owned(),
            "the step of `blackbox` of blackbox.yml that joins the farm's network has an `if:`",
        ),
        (
            "        run: cargo xtask farm-config ".to_owned(),
            "        if: ${{ vars.FARM_ADDRESS != '' }}\n        run: cargo xtask farm-config "
                .to_owned(),
            "the step of `blackbox` of blackbox.yml that runs `cargo xtask farm-config` has an `if:`",
        ),
        (
            "          name: assets-linux-x86_64\n          path: dist\n".to_owned(),
            "          name: assets-linux-x86_64\n          path: dist\n          run-id: 1\n"
                .to_owned(),
            "blackbox.yml names `run-id`",
        ),
        (
            "on:\n  workflow_call:\n".to_owned(),
            "on:\n  workflow_call:\n    inputs:\n      skip:\n        type: boolean\n".to_owned(),
            "blackbox.yml names `inputs`",
        ),
        (
            "    timeout-minutes: 120\n".to_owned(),
            "    timeout-minutes: 120\n    continue-on-error: true\n".to_owned(),
            "blackbox.yml names `continue-on-error`",
        ),
    ] {
        red(&plant("blackbox.yml", &from, &to), words);
    }
}

#[test]
fn the_gate_tests_this_runs_deb_on_the_farm_with_both_suites() {
    // Catches: a gate that tests another file (not this run's assets, or the sums of another
    // artifact), builds its own kbf, never joins the farm or writes its buckconfig, joins twice,
    // runs a command that leaves out the executor's contract tests or the black-box package or the
    // sums, or does its steps in an order where the gate runs before what it needs, or that a later
    // step follows.
    red(
        &plant(
            "blackbox.yml",
            "          name: assets-linux-x86_64\n",
            "          name: assets-linux-arm64\n",
        ),
        "the job `blackbox` of blackbox.yml has no step that downloads `assets-linux-x86_64` into `dist`",
    );
    red(
        &plant(
            "blackbox.yml",
            "          path: sums\n",
            "          path: dist\n",
        ),
        "the job `blackbox` of blackbox.yml has no step that downloads `sha256sums` into `sums`",
    );
    red(
        &plant(
            "blackbox.yml",
            "      - run: cargo build -p xtask --locked\n",
            "      - run: cargo build -p xtask --locked\n      - run: cargo build --locked -p kbf-cli --bin kbf\n",
        ),
        "the job `blackbox` of blackbox.yml builds `kbf`",
    );
    let join = "      - name: Join the farm's Tailscale network\n        uses: tailscale/github-action@d1b6cd204f8dceda5b3eaad7f1f767be390056cd # v4.2.0\n        with:\n          oauth-client-id: ${{ vars.TS_CLIENT_ID }}\n          audience: ${{ vars.TS_AUDIENCE }}\n          tags: tag:ci\n";
    let found = plant("blackbox.yml", join, "");
    red(
        &found,
        "the job `blackbox` of blackbox.yml has 0 steps that use tailscale/github-action, not one",
    );
    red(
        &found,
        "the job `blackbox` of blackbox.yml has no step that joins the farm's network",
    );
    red(
        &plant("blackbox.yml", join, &format!("{join}{join}")),
        "the job `blackbox` of blackbox.yml has 2 steps that use tailscale/github-action, not one",
    );
    red(
        &plant(
            "blackbox.yml",
            "        run: cargo xtask farm-config ",
            "        run: cargo xtask farm-configure ",
        ),
        "has no step that runs `cargo xtask farm-config`",
    );
    for dropped in [
        " --build //crates/kbf-executor-contract:test",
        " --blackbox //crates/kbf-blackbox:",
        " --sums sums/SHA256SUMS",
    ] {
        red(
            &plant("blackbox.yml", dropped, ""),
            "the job `blackbox` of blackbox.yml has no step that runs the gate",
        );
    }
    red(
        &plant(
            "blackbox.yml",
            &gate_step(),
            &format!("{}      - run: echo done\n", gate_step()),
        ),
        "the gate is not the last step of `blackbox` of blackbox.yml",
    );
    let gate = format!(
        "      - name: The black-box suites on the build farm, with this run's kbf .deb\n{}",
        gate_step()
    );
    let mut files = super::super::tests::real();
    files.blackbox = files.blackbox.replace(&gate, "").replace(
        "      - name: Join the farm's Tailscale network\n",
        &format!("{gate}      - name: Join the farm's Tailscale network\n"),
    );
    red(
        &super::super::problems(&files).expect("read"),
        "the job `blackbox` of blackbox.yml does not download the run's files, join the farm's network and write its buckconfig before it runs the gate",
    );
}
