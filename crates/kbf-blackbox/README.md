# kbf-blackbox

The black-box contract suite of `kbf frontend`. One component is under test, the frontend, through its external interfaces only: its REAPI
listener, its operator API (`/readyz`, `/metrics`, the drain status), its exit, and what it writes to its object store. Every other component
is a stand-in, or a third-party program:

| what the frontend talks to | in the suite |
|---|---|
| the job service | `FakeJobServer` (`kbf-job-client`'s `fake` feature), in the driver's process, with one Linux host |
| the object store | the S3 service of `kbf-objstore`'s `testkit` in the driver's process, or SeaweedFS 4.54 (`weed server`) for the large-object cases; either behind the fault proxy (`src/proxy.rs`) |
| the state store | a database of its own on a Postgres server, made for the case with `synchronous_commit` on and brought to the binary's own schema by its `kbf boot-check --mode=frontend`, the step a deploy runs before the frontend starts |
| the base tree | a bundle of the binary's own commit (`kbf --version --json`), written by the driver |

No two components of ours run together: the frontend is the only kbf process a case starts.

## The cases

Each case makes one contract's fault or load and checks what the frontend does while it lasts and after. A case passes on what it saw, never
on how long anything took: every wait has a hang guard (`src/wait.rs`), which fails a frontend that never does what the case waits for.

| contract | case | what it asserts |
|---|---|---|
| K1 start | `start-store-faults` | a store that answers the base tree's publish 503 SlowDown, 500 and a closed connection, then answers again: no exit, `/readyz` 200, every object of the tree (the root among them) in the store |
| K1 start | `start-store-down` | a store that answers 503 for good: exit 1 once `--pack-store-start-wait-secs` is spent, the last words naming the bound and the 503 |
| K2 publish | `base-publish-in-flight` | a tree of 2,301 objects: exactly 16 calls in flight (the proxy holds each `HEAD` at a gate the case opens every 16), every object written, the root last |
| K3 presence | `presence-not-found` | packs answering 404 while the index keeps their rows: each Execute refused `MISSING` is followed by a FindMissingBlobs naming those blobs, and uploading them again makes the Execute taken |
| K3 presence | `presence-empty-read` | the same for packs the store holds no bytes of: a ranged read answers 416 InvalidRange while `HEAD` still answers |
| K3 presence | `presence-refused` | ranged reads answering 503 for good: Execute refused UNAVAILABLE (never `MISSING`), nothing reported missing, the loss guard's first look logged; taken once the store answers |
| K3 presence | `presence-transient` | reads with no answer: UNAVAILABLE, nothing reported missing, no look taken; one 503 after: taken with no upload |
| K4 drain | `drain-owed-answers` | SIGTERM with a large `BatchReadBlobs`, a large ByteStream read (a client that has stopped reading) and an Execute in flight: the Execute gets its answer, the process does not exit until both reads are written to their end, then exits 0 |
| K4 drain | `drain-bound` | `--shutdown-timeout-secs=1` with two uploads open: both answered UNAVAILABLE with the drain's message, exit 0 |
| K4 drain | `drain-second-sigterm` | a second SIGTERM with an Execute and two uploads open: all UNAVAILABLE, never cancelled, exit 0 |
| K5 large put | `large-put-cut-store` | a blob over 64 MiB whose put to the store is cut before its first byte: no object of the wrong length stays under `cas/l/<sha256>`, FindMissingBlobs reports it missing while it is not whole, an upload again replaces it |
| K5 large put | `large-put-cut-client` | the same when the client stops in the middle of the upload |

## Running it

On the farm, each contract is a `blackbox_test` of `BUCK` (buildrules' `rules/blackbox`): the released kbf `.deb` put onto the farm's base
image, and the driver run with that root. Run one with `buck2 test //crates/kbf-blackbox:<contract>` (`start`, `publish`, `presence`,
`drain`, `large_put`). The driver's directory holds buildrules' `pg_run` and Postgres tree, SeaweedFS's release archive and the list of its
cases; with no Postgres server named, the driver runs itself again under `pg_run`.

### The release gate

A release waits for these tests. The pipeline's stage `blackbox` (`.github/workflows/blackbox.yml`) runs `cargo xtask farm-gate`, which copies
the run's linux-x86_64 kbf `.deb` (held to the run's `SHA256SUMS`) to `candidate/kbf.deb` of this directory and runs every `blackbox_test` of
`BUCK` with `-c blackbox.kbf_deb=candidate/kbf.deb`: the package is then that file, not the pin. The gate is red unless each test passes
(docs/farm.md, "The release gate"). `-c blackbox.kbf_deb` names a file under `candidate/` (which git ignores), and is refused beside
`-c blackbox.kbf_url`.

### Runs against older releases

The package is the pin `candidate = "kbf"`; `-c blackbox.kbf_url=... -c blackbox.kbf_sha256=... -c blackbox.kbf_size=...` runs the cases
against another release's `.deb` (`https://github.com/komira-ai/kbf/releases/download/<tag>/kbf-<commit>-linux-x86_64.deb`). A release
before the fix of a contract's incident fails that contract's test.

### In CI

`tests/cases.rs` runs every case with the driver against the `kbf` of the same build (`target/<profile>/kbf`) and the test run's Postgres
server (`KBF_TEST_POSTGRES_URL`); the large-object cases run once over a stand-in for `weed server` (`kbf-blackbox-weed-stand-in`, the
in-process S3 service behind the fault proxy) and once over the in-process service alone.

By hand: `kbf-blackbox --kbf <path> --postgres-url <url> [--seaweedfs <linux_amd64.tar.gz>] [--case <name>]...`.
