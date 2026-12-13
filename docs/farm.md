# The farm lane: the workspace with Buck2 on the build farm, as a shadow

Cargo is kbf's build, and that does not change. CI's gate (`ci.yml`, the required checks `lint` and
`test`), the coverage floors, the macOS jobs and every release (`artifacts.yml`, the seed build the
seed lint holds to plain cargo on GitHub-hosted runners) use cargo alone.

The farm lane builds the same workspace a second way, as a shadow: with Buck2, through
[buildrules](https://github.com/komira-ai/buildrules)' Rust rules, every action on the
remote-execution build farm or taken from its cache. `.github/workflows/farm.yml` runs it on every
push to `main` and on every pull request from a branch of this repository (not a fork's, not
Dependabot's). It is not a gate: no check of it is required, it never runs in the merge queue, and
a build farm outage turns it red and holds nothing. Nothing of it is shipped.

One farm run does gate: the release gate (`.github/workflows/blackbox.yml`, the pipeline's stage
`blackbox`, below). A build farm outage turns it red, and that holds the release.

## What it builds

`buck2 build //:ci` runs three steps for each member of the workspace, but where the member's
`[package.metadata.buildrules]` leaves one to `ci.yml` (below):

- `:fmt`: the pinned `rustfmt --check` over the files `cargo fmt` reads;
- `:lint`: clippy over the library, the binaries and every test target, with `[workspace.lints]`
  and `clippy.toml`, warnings as errors;
- `:test`: each test target run as a build action. Its `.passed` marker exists only if every test
  of the target passed, and a cached marker means the tests passed on byte-identical inputs.

Every target also runs `//:check`, which is red unless the generated table matches the Cargo files.

The summary line must read `Commands: N (cached: N, remote: N, local: 0)`: no action ran on the
runner. `farm.yml` runs the build as one command, `cargo xtask farm-build`
(`crates/xtask/src/farm.rs`). It refuses to start without the build farm's worker property set,
refuses a stale generated table and hands over its fix (below), fails a build that does not say
`local: 0`, and stops buck2's daemon however the build ended.

The files of the build, all generated or written once by `buildrules`; cargo reads none of them:

| file | what | written by |
|---|---|---|
| `.buckconfig` | the cells, buildrules pinned by commit, the execution platform | `buildrules init` |
| `toolchains/`, `platforms/` | the pinned Rust toolchain and the remote execution platform | `buildrules init` |
| `BUCK` | `cargo_workspace`, and the root files members read, exported by reference | by hand, once |
| `crates/*/BUCK` | one `cargo_package` per member | `buildrules cargo adopt`, once; then by hand (`extra_srcs`, below) |
| `[package.metadata.buildrules]` in each member's `Cargo.toml`, `[workspace.metadata.buildrules]` in the root's | the policy: which steps `//:ci` runs | `buildrules cargo adopt`, then by hand |
| `buildrules.lock.bzl`, `buildrules.bzl`, `third_party/buildrules/` | Cargo's unit graph of every member; every crates.io crate as a unit pinned by SHA-256; each git dependency (jobscheduler's and tierstore's crates) as GitHub's archive of its pinned commit, by SHA-256 and size (`git_archives.tsv`) | `buildrules sync`; never edited by hand |

`Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml` stay the source. `//:check` fails every
target when the generated table no longer matches them.

## A stale table: the fix is a patch of the run

A pull request that changes a manifest or the lock and not the table makes the table stale. This
includes a move of the jobscheduler or tierstore pin. You do not need `buildrules` to fix it: the
job makes the fix and hands it to you (`crates/xtask/src/farm/table.rs`).

1. Before the build, the job builds the `buildrules` command line from the pinned buildrules cell
   on the build farm (`buildrules//cli:buildrules`) and runs `buildrules check`.
2. When check finds the table stale or a generated file missing, the job runs that
   `buildrules sync` on the runner (which has the network a new git commit's archive needs),
   checks the table again, and writes what sync changed as a patch. It fails without building.
   Its error and the job's summary name the inputs that changed, list the files the patch changes,
   and give the one command that applies it; the patch is the run's artifact `buildrules-sync`.
3. You read the patch and apply it from a checkout of the branch, then commit and push:

   ```sh
   gh run download <run id> -R komira-ai/kbf -n buildrules-sync -D buck-out/buildrules-sync-<run id> && git apply buck-out/buildrules-sync-<run id>/buildrules-sync.patch
   ```

   The summary prints it with the run's id filled in. `buck-out/` is ignored by git. On a pull
   request the job's checkout is the merge of the branch into main, so the patch is made against
   that merge; if `git apply` refuses it, merge main into the branch and push, and the next run
   carries a new patch.

buildrules can also sync on the farm (`cargo_sync`, with no network), but not this workspace yet: a
member of a git dependency that inherits its own root's `workspace.dependencies` does not resolve
there (komira-ai/buildrules#187). So `BUCK` declares no sync target, and the sync with the network
above is the one way to regenerate the table.

The job does not push the regenerated files to the branch itself: that needs a token that can
write to the repository, in the one job that holds an OIDC token and runs a pull request's code;
a push made with the job's own token starts no workflow; and a generated change of thousands of
lines would land on the branch unread. A patch the contributor applies keeps the job read-only and
the change reviewed.

A Buck2 action sees only its declared inputs. A library unit sees `src/` and `build.rs`, a test
target `tests/`, and a build script its whole package. A file a unit reads beyond that is declared
in the member's BUCK file (`extra_srcs`), with the reason in a comment there.

## What stays in ci.yml, and why

A farm action has its declared inputs and nothing else: no network, no `PATH` but buildrules'
busybox directory, no git checkout, not root, no Docker or systemd, and only the Postgres
buildrules starts, which runs with `synchronous_commit` off. buildrules' test gate refuses a
test target that has an `#[ignore]`d test, because an ignored test is a test that never runs, and
`:test` runs a whole test target, so it cannot leave one slow test out as the pull-request profile
does. Each member below says why in its `[package.metadata.buildrules]`, and its tests run in
`ci.yml` alone.

**Built and linted, tests in ci.yml** (`ci = ["fmt", "lint"]`):

| member | why its tests stay hosted |
|---|---|
| `host-step` | `tests/fs_real.rs` holds an `#[ignore]`d test |
| `kbf-front` | its library tests and `tests/measure_hit.rs` hold `#[ignore]`d tests; slow tests (`large_blobs`, `proxy`, `write_group`) |
| `kbf-host` | its library tests hold an `#[ignore]`d test |
| `kbf-host-install` | its `real_drop`, `real_linux_unit` and `update_rehearsal*` targets hold `#[ignore]`d tests (root, systemd) |
| `kbf-image` | `tests/live.rs` holds `#[ignore]`d tests |
| `kbf-installer` | its library tests and `tests/real_gh.rs` hold `#[ignore]`d tests; a slow test (`binary`) |
| `kbf-integration-test` | its real-service targets hold `#[ignore]`d tests; the repository lints read the whole repository; Postgres |
| `kbf-log` | `tests/golden_corpus.rs` holds an `#[ignore]`d test |
| `kbf-meta` | `tests/evict.rs` holds an `#[ignore]`d test |
| `kbf-raft` | `tests/sim` holds an `#[ignore]`d test; slow tests (`sim`) |
| `kbf-server` | `tests/s3.rs` and `tests/state_golden.rs` hold `#[ignore]`d tests; slow tests; Postgres |
| `kbf-sim` | its `determinism` and `toy_counter` targets hold `#[ignore]`d tests |
| `kbf-sim-cell` | `tests/cell.rs` holds an `#[ignore]`d test; slow tests (`cell`, `write_path`, `write_tier`) |
| `kbf-task` | its `network`, `probe` and `sandbox` targets hold `#[ignore]`d tests |
| `kbf-updater` | `tests/root_part_root.rs` holds an `#[ignore]`d test |
| `mdm-core` | `tests/installed_host.rs` holds an `#[ignore]`d test |
| `update-rights` | its `boot_root` and `rights_root` targets hold `#[ignore]`d tests (root) |
| `kbf-cli` | slow tests (`rehearsal_in_a_box`) |
| `kbf-history` | a slow test (`history`) |
| `kbf-transfer` | slow tests (`engine`) |
| `xtask` | a slow test (`check_asset`) |
| `kbf-pack-adopt`, `kbf-pack-index`, `kbf-setup`, `kbf-state-copy` | Postgres with `synchronous_commit` on, which the state store requires; buildrules' Postgres runs with it off (komira-ai/buildrules#166). `kbf-state-copy` also reads `kbf-server`'s golden state file |
| `kbf-signer` | its Unix sockets, below the test's temporary directory, are longer than a socket path may be on the farm |
| `kbf-enroll` | a config test expects `/proc/self` to be a symlink root owns, which it is not inside a farm action |
| `kbf-coverage` | its command-line tests run git and read the repository's `coverage-floors` |
| `kbf-deploy` | its HTTPS and mdm tests load the host's trusted root certificates, which a farm action has none of; one test reads a document of the repository |
| `kbf-harness` | its stand-in test looks for a binary cargo builds beside the test binary in `target/` |
| `kbf-blackbox` | its case tests start the `kbf` binary cargo builds beside the test binary in `target/`, over Postgres with `synchronous_commit` on |
| `kbf-coordinator` | its binary's tests need the host's trusted root certificates; `tests/container_unit.rs` reads the container's unit file and Dockerfile from the repository's packaging |

No member declares buildrules' Postgres fixture (`postgres = { url-env = ... }`): every member
whose tests need Postgres either needs it durable (above) or is left to `ci.yml` for another reason.

Some checks only `ci.yml` makes, for every member:

- Coverage: the floors of `coverage-floors` are cargo-llvm-cov's, measured on the fast tests.
- Doctests: buildrules does not run them.
- The macOS tests (`ci.yml`'s `task-macos` and `beta.yml`'s `native-macos`, after the merge), the
  Arm run, and the jobs that need root, systemd, Docker or a service other than Postgres (`beta.yml`).

## The release gate: the black-box suites on the farm

The pipeline of a push to `main` (`.github/workflows/pipeline.yml`) has a stage `blackbox`
(`.github/workflows/blackbox.yml`) beside `artifacts-sign` and `smoke`, and the release follows the
pipeline's success only: a red stage is no release. Its job downloads the linux-x86_64 files of the
run's `artifacts` stage and the run's `SHA256SUMS`, joins the farm's network as `farm.yml` does, and
runs one command, `cargo xtask farm-gate` (`crates/xtask/src/farm/gate.rs`):

1. the kbf `.deb` must be the file `SHA256SUMS` lists under its name, with that digest;
2. buck2 must have the worker property set, as for `farm-build`;
3. the `.deb` is copied to `crates/kbf-blackbox/candidate/kbf.deb` (git ignores the directory), and
   every buck2 call is given `-c blackbox.kbf_deb=candidate/kbf.deb`, which makes that file, not
   the pinned release, the package of the black-box tests (`crates/kbf-blackbox/BUCK`);
4. `buck2 uquery "kind('_blackbox_test', //crates/kbf-blackbox:)"` lists the tests: every
   contract of that package, so a new one joins the gate with no change to the workflow;
5. `buck2 build //crates/kbf-executor-contract:test`: the executor's contract tests, run as a build
   action on the farm;
6. `buck2 test` of every black-box test: each a farm job on the farm's base image, the `.deb` put
   onto it, its driver run against stand-ins.

It is red unless each step passed, every action ran on the farm (`local: 0` for the build and for
the tests), and the `Tests finished:` line counts one pass per black-box test and nothing else.
`buck2 test` says `NO TESTS RAN` and exits 0 when it finds no test; that is red here. Nothing skips
it: the workflow has no input, the job no `if:` but the push to main, the step no `if:` and no
`continue-on-error`, and with no farm configured `farm-config` refuses and the job is red. The
pipeline lint (`crates/kbf-integration-test/tests/pipeline_workflow/gate.rs`) holds the workflow
to that.

To run what the gate runs against another `.deb` (an older release's, to see a contract go red):

```sh
mkdir -p crates/kbf-blackbox/candidate && cp <the .deb> crates/kbf-blackbox/candidate/kbf.deb
buck2 test -c blackbox.kbf_deb=candidate/kbf.deb //crates/kbf-blackbox:drain
```

## Running it yourself

You need buck2 (the release in buildrules' `tools/buck2`) and a `.buckconfig.local` (gitignored)
that names the build farm: `[buck2_re_client]` with the endpoints and instance, and
`[buildrules_re] linux_x86_64_properties` with the worker property set
(`.buckconfig.local.example` has the keys). This repository holds neither. Then:

```sh
buck2 build //crates/kbf-types:test    # one member's tests
buck2 build //:ci                      # what farm.yml builds
buck2 log what-failed                  # the failing actions and their commands
```

Read the summary line: `local` must be 0. There is no local execution platform, so with no farm
configured nothing runs on your machine.

## How the job reaches the build farm

The build farm is on a private Tailscale network. The job joins it with
`tailscale/github-action`, pinned by commit, as an ephemeral node tagged `tag:ci`, with the job's
OIDC token (workload identity federation: no secret is stored). Its inputs are the organisation's
variables `TS_CLIENT_ID` and `TS_AUDIENCE`. Then `cargo xtask farm-config`
(`crates/xtask/src/farm_config.rs`) masks the farm's address in the log (as given, its host, and
every address the host resolves to, which buck2's connection errors print) and writes the farm's
buckconfig under `~/.buckconfig.d`, where buck2 reads it, from `FARM_ADDRESS`, `FARM_INSTANCE`,
`FARM_TLS` and `FARM_LINUX_X86_64_PROPERTIES`. It refuses an empty value, so a run without the
variables never builds on the runner.

That join is why the job holds `id-token: write` on a pull request, the one job of this repository
that does. The workflow lint (`crates/kbf-integration-test/tests/workflows/farm.rs`) holds it to:

- exactly that scope and `contents: read`, under a top-level `permissions: {}`;
- the exact `if:` that skips a fork's pull request (which gets no OIDC token) and Dependabot's;
- the Tailscale step's inputs exactly the variables above, pinned by a full commit, and exactly one
  such step;
- `cargo xtask farm-build` of `//:ci` after the join;
- the triggers, the one job and its runner;
- across every workflow, no other job a pull request or the merge queue starts that holds
  `id-token: write`.

If that `if:` were wrong, pull-request code would get this repository's OIDC token, and with it a
place on the build farm's network. The job names no secret and holds no other write scope.

A pull request's build and a build of `main` share the build farm's action cache, as every build of
every repository on the build farm does. The cache is keyed by the action's digest, so a result is
reused only for byte-identical inputs and command.
