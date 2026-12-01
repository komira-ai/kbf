# Backfilling the L2 sidecars of tree lists, deleting the older manifests, and sampling live keys for the audit

A tree list is written at `cas/l/<id>`, `<id>` the SHA-256 of its bytes. With dual emission
(tierstore's `docs/design/fetch-cache-serve.md`, 3.5) the frontend also writes its L2 sidecar at
`cas/l2/<id>`, made from the SHA-256 of every 1 MiB cell of every object the list names. The
frontend writes a sidecar from cells the pack index already holds, and from the list itself for a
whole object `cas/l/<sha256>` of at most 1 MiB (one cell, whose SHA-256 is the key). When another
object the list names has no recorded cells (a job's output, a pack written before cells were
recorded or adopted, a whole object over 1 MiB a client uploaded or found in the store), the
frontend reads each such object once at the list's write, records its cells and writes the
sidecar before the list is handed to a job (`kbf_l2_cells_read_objects_total`); the next list
naming those objects reads nothing. Only when those reads, or the sidecar's own reads or write,
fail is the tree recorded **unlisted** in the pack index, counted
(`kbf_l2_sidecar_missing_total`, or `kbf_l2_sidecars_total{result="failed"}`) and queued for the
frontend's fill: one task reads the list's objects that have no cells, once each, records them,
writes the sidecar and drops the row (`kbf_l2_sidecar_fills_total`). The trees left unlisted are
those the fill could not do either: its queue was full (`dropped`), an object was lost (such a
tree is not queued), the store or index failed, or the frontend stopped first. The frontend
records the cells of the kbf base tree's objects as it publishes the tree.

Only trees a frontend of this release wrote are recorded: a list written by an earlier release has
no row, so the pass over the unlisted trees does not cover it. It gets its sidecar when a frontend
writes its list again (the next run of its action after the tree memo lapses), on the executor's
miss path when a host refuses it, or from the scan of the bucket (`--scope all-lists`, below).

`kbf-l2-backfill` gives those trees their sidecar, id-preserving: the list is not rewritten, and
its id does not change. For each unlisted tree it reads the list, reads once each object the list
names that has no recorded cells, records the cells in the pack index, writes the sidecar
create-only, and drops the tree's unlisted row. It does the work of
`kbf_front::action_tree::Sidecars::backfill`, the same engine as the frontend's miss path.

With `--scope all-lists` it then also scans the bucket for every stored version 2 tree list
that has no sidecar, whether or not the index has a row for it, and handles each the same way.

It also takes the live-key sample that `tierstore store audit --keys` reads (below).

With `--scope old-manifests` it is a run of its own that deletes the manifests of the older
formats instead of giving them a sidecar ([below](#deleting-the-older-manifests)).

It is a binary of its own (crate `kbf-l2-backfill`), not a verb of `kbf`. **It is an
operator-only step.** An apply writes to the production database and bucket, so it runs only
when a person who administers the farm has chosen to. Nothing in kbf runs it. A dry run writes
nothing to the index or the bucket.

## When to run it

1. **After the dual-emission release is deployed** to every frontend, so that no frontend writes
   a list without trying its sidecar. The backfill takes only trees recorded unlisted: a tree
   whose sidecar a frontend tried and could not write.
2. **Off-peak.** The backfill reads packs once: it reads every object it records cells of, whole,
   from the store. Use `--trees-per-second` to bound it; start low.
3. **Before readers roll** to the release that reads only the sidecar, so that recent trees have a
   sidecar before any reader needs it. `--within-days` (default 14) is how far back the unlisted
   trees are taken from, by when they were last recorded.
4. **Dry run first**, then the same command with `--mode apply`, then again until it reports
   `trees 0`.
5. **Once, for the lists of earlier releases** (`--scope all-lists`), in the order of
   [the scan runbook](#scanning-the-bucket-for-lists-with-no-sidecar).

## The command

```text
kbf-l2-backfill --store-endpoint http://s3.example:9000 --store-bucket kbf-packs \
    --store-credentials-file /etc/kbf/l2-backfill-keys.json \
    --pack-index 'postgres:///kbf?host=/run/postgresql' \
    --mode apply --trees-per-second 5 --report-json l2-backfill-report.json
```

| Flag | Meaning |
|---|---|
| `--store-endpoint <url>` | the S3-compatible store the frontends write their packs and tree lists to, `http://host:port`. A `file://` store is refused (exit 2) |
| `--store-bucket <bucket>` | the frontends' `--pack-store-bucket` |
| `--store-region <region>` | the signing region (default `us-east-1`) |
| `--store-credentials-file <path>` | the key pair, as JSON `{"access_key_id": "...", "secret_access_key": "..."}`, in a file that group and others cannot access (mode 0600 or 0400). The secret is never a flag. A dry run needs a key that may read (and, with `--scope all-lists` or `old-manifests`, list the bucket); an apply, one that may read and create objects under `cas/l2/`, or with `--scope old-manifests` one that may list, read and delete under `cas/l/` |
| `--pack-index <url>` | the Postgres state store that holds the pack index, as a URL with no password, such as `postgres:///kbf?host=/run/postgresql` (a server that asks for one gets it from PGPASSWORD or `~/.pgpass`, see [kbf-modes.md](kbf-modes.md#the-state-stores-password)). Its schema must have the cell and unlisted-tree tables (migration 5) |
| `--mode dry-run\|apply` | `dry-run` (the default) writes nothing; `apply` reads the objects and writes the sidecars, or with `--scope old-manifests` deletes the older manifests |
| `--scope unlisted\|all-lists\|old-manifests` | `unlisted` (the default) handles the trees the index records as unlisted. `all-lists` does that first, then scans the bucket for every version 2 tree list without a sidecar (below). `old-manifests` does no backfill: it counts or deletes the older manifests ([below](#deleting-the-older-manifests)). The key must be allowed to list the bucket for either of the last two |
| `--start-after <id>` | with `--scope all-lists` or `old-manifests` only (otherwise exit 2): resume the listing after this tree id, 64 lowercase hex digits, as the report's `last_key` gives it |
| `--within-days <n>` | take the unlisted trees last recorded within `n` days (default 14, at least 1); it does not bound the scan |
| `--older-than-minutes <n>` | with `--scope old-manifests`: keep every object the store says was written less than `n` minutes before the run started (default 60, at least 60; less is a usage error, exit 2) |
| `--trees-per-second <n>` | the most trees handled a second; each is a read of the list and, in an apply, of its unrecorded objects. In the scan it spaces each read of an object's first bytes and, in an apply, each list handled. A tree that took longer than the spacing is followed at once by the next |
| `--limit-trees <n>` | stop after `n` trees (at least 1); the report says `all handled false`. Run again to go on: a tree done is no longer unlisted. The scan has its own count of `n` lists handled (written, or counted in a dry run) and stops with `last_key` in the report, which `--start-after` takes |
| `--report-json <path>` | write the report here when the run ends, whichever way it ends |
| `--audit-keys-out <path>` | write the live-key sample here (below); refused with `--scope old-manifests` (exit 2) |
| `--audit-keys <n>` | the sample's size (default 1000); needs `--audit-keys-out` |
| `--audit-seed <n>` | the sample's seed (default: from the clock); needs `--audit-keys-out` |

There is no `--force`, and no flag skips a check.

### What each mode does

- **Dry run** (no sample): lists the unlisted trees in the window and asks the store whether each
  list `cas/l/<id>` is there (a length request). It reads no object and writes nothing. The
  report says how many trees an apply would handle (`would write`) and how many lists are gone.
- **Apply**: for each tree, reads the list whole; `Sidecars::backfill` reads once each object it
  names that has no recorded cells (in windows of 8 MiB, hashing as they arrive), records the
  cells, writes the sidecar create-only (one already written is kept) and drops the unlisted row.
- **Scan** (`--scope all-lists`, after the pass over the unlisted trees; see below): lists
  `cas/l/` and `cas/l2/`. A dry run reads the first 8 bytes of each candidate and counts the
  lists with no sidecar; an apply reads each whole and writes its sidecar as above.
- **Dry run with `--audit-keys-out`**: the sample alone. No tree is looked at, so the run needs
  the index only (the store flags are still required, and not used).
- **Apply with `--audit-keys-out`**: the backfill, then the sample.

### What happens to a tree that cannot be done

| Count | Meaning | Unlisted row |
|---|---|---|
| `gone` | the store no longer has the list `cas/l/<id>` | dropped in an apply (nothing to write a sidecar of) |
| `lost` | an object the list names is not in the store: the tree is not present. The frontend's miss path republishes or rebuilds it | kept |
| `failed` | any other failure: the store or the index failed, or the bytes are not a version 2 list | kept |

The first 100 lost and failed trees are listed in the report with the engine's words.

## Scanning the bucket for lists with no sidecar

`--scope all-lists` adds a pass after the one over the unlisted trees (so the rows are handled and
dropped first). It walks `cas/l/` and `cas/l2/` of the bucket in key order, a page of 1000 keys of
each at a time, and joins them by id. For each key `cas/l/<id>`:

- a name that is not 64 lowercase hex digits is counted `not ids` and skipped;
- an id that has `cas/l2/<id>` is counted `with sidecar`;
- an object of under 64 bytes is counted `too small`, and one over the longest list a reader takes
  (256 MiB) `too large`: neither is a list, and neither is read;
- of the rest, the first 8 bytes are read and compared with the magic of a version 2 list. Those
  that differ (a whole object a frontend stored under `cas/l/`) are counted `not a list`. The others
  are counted `lists`; a dry run counts each `would write`, and an apply reads it whole, checks that
  its SHA-256 is the id (otherwise `failed`) and hands it to `Sidecars::backfill`.

An apply gives each of these outcomes: `written`, `gone` (the store no longer has the list when it is
read), `lost` (an object the list names is not in the store; no sidecar is written), `not a list`
(the bytes begin with the magic and the engine does not open them as a list: not a failure) and
`failed`. A listing that fails ends the scan: the report says `all handled false`, the sidecars
written stay written, and the status is 1.

The scan is read-only in a dry run, and it is run by an operator once: nothing starts it. It reads
the first 8 bytes of every object of 64 bytes or more in `cas/l/` that has no sidecar, which includes
the whole objects the frontends store there, so on a large bucket start with a low
`--trees-per-second`, and use `--limit-trees` and `--start-after` to go on in steps.

Runbook, in this order:

1. A dry run with `--scope all-lists` to count: `lists` and `would write` are the lists with no
   sidecar.
2. `--mode apply --scope all-lists`, with `--trees-per-second` set low at first.
3. Apply again until an apply reports `written 0` and `failed 0`. A dry run does not open the
   lists, so its `would write` stays above 0 by the lists an apply reports `lost` or `not a list`,
   and by no others. A list counted `lost` names an object the store does not have: no host can
   place that tree, and the executor's miss path republishes it when it is next asked for.

## Deleting the older manifests

The manifest of a tree is now its L2 list, `cas/l2/<id>`. The older formats, the version 1 manifests
(one JSON object per directory) and the version 2 tree lists, are at `cas/l/<id>` among the whole
objects. `--scope old-manifests` deletes those that have no new manifest beside them, rather than
giving each its sidecar: a tree whose manifest is deleted is written again, in the new format, the
next time a build needs it. Only manifest objects are deleted; packs and whole objects stay, but a
whole object whose bytes are themselves a manifest tierstore reads under its key (a build's file
that is one), which cannot be told from a manifest.

The run lists `cas/l/` and `cas/l2/` in key order, a page of 1000 keys of each at a time, joins them
by id, and for each key `cas/l/<id>` keeps:

- a name that is not 64 lowercase hex digits (`not ids`);
- an id that has `cas/l2/<id>` (`with new manifest`);
- an object under 21 bytes, the shortest version 1 manifest (`too small`), or over 256 MiB, the
  longest tree list a reader takes (`too large`);
- an object the listing gives no write time for (`no time`), or that the store says was written
  less than `--older-than-minutes` before the run started (`written within`);
- an object whose first 8 bytes begin neither a version 1 manifest as kbf writes one (`{"v":1,`)
  nor a version 2 tree list (its magic) (`not manifests`);
- an object that begins a version 1 manifest and is over 64 MiB, the longest one a reader takes
  (`not manifests`, unread);
- an object the pack index records a pack under, a large blob of the CAS (`blobs`);
- an object that, read whole, is not a manifest tierstore reads under its key: its SHA-256 is not
  the id, or tierstore's reader of that format refuses it (`not manifests`).

What is left is counted as a version 1 manifest or a version 2 list. A dry run counts it and its
bytes (`would delete`); an apply deletes it (`deleted`). A read, a delete or a question to the pack
index that fails keeps the object, is counted `failed` and listed, and makes the exit status 1; an
object the store no longer has when it is read is `gone`. `--trees-per-second` spaces each read of
first bytes and each delete, `--limit-trees` stops after that many manifests with the report's
`last_key`, and `--start-after` goes on from it. A listing that fails ends the run with status 1.

**Read times.** No record says when a manifest was last read: a node reads it through its own
cache, and the store keeps only the time it was first written (a create-only write of a key it
holds changes nothing). The window of `--older-than-minutes` is that write time, so a manifest
written earlier and handed to a job within the window can be deleted. That job's start is then
refused, and the frontend writes its tree again; neither costs the operation an attempt:

- in the provider form, the host says `no tree list at <key>`: the run is `list-refused`, and the
  frontend writes the list again with its sidecar;
- in the manifest form, the host says `cannot fetch manifest <sha256>: upstream 404`: the frontend
  drops what its memos say of that manifest and writes the next tree checked, every manifest of it
  stored again; the run is counted `infra`.

The first two of these runs in an operation, with the refused lists, spend none of its attempts
([kbf-modes.md](kbf-modes.md)). A frontend that still remembers a deleted tree (its memo of a tree
lasts 600 s) hands it out once more and takes the same path.

Runbook, in this order:

1. Every frontend runs the release that writes a tree's L2 list at its write, and the release
   that runs a start refused for a deleted manifest again without spending an attempt.
2. A dry run: `--scope old-manifests`. Read `v1 manifests`, `v2 lists` and `would delete` (and its
   bytes); `failed` is 0.
3. `--scope old-manifests --mode apply`, with `--trees-per-second` set low at first.
4. A dry run again: `would delete` is the manifests written since the first run's window, and
   those only.

## The check before tierstore refuses a tree with no sidecar

A node counts in `tierstore_l2_sidecar_missing_total` each `Prepare` of a tree whose sidecar it
did not find; today it then places the tree from its list. Tierstore may refuse such a tree
(`ListVersionUnsupported`, which the executor's miss path answers by writing the sidecar) once:

1. Every frontend runs the release that reads a list's cell-less objects at its write.
2. An apply of the scan above has reported `written 0` and `failed 0`, and its `lost` lists are
   trees no host can place in any case; or, in its place, an apply of
   [the deletion of the older manifests](#deleting-the-older-manifests) has reported `failed 0`.

There is no waiting period between these steps and the refusal. Afterwards,
`increase(tierstore_l2_sidecar_missing_total[1h])` on every node and
`increase(kbf_l2_sidecar_missing_total[1h])` on every frontend are expected to stay 0.

A non-zero count names a list some writer handed out with no sidecar: run the scan's dry run
again to find it (its id is in `cas/l/` with no `cas/l2/`).

## The report

Printed, and written as JSON with `--report-json`:

```json
{
  "mode": "apply",
  "backfill": {
    "within_days": 14, "trees_seen": 3, "written": 2, "would_write": 0, "gone": 1, "lost": 0,
    "failed": 0, "objects_read": 5, "bytes_read": 3145741, "finished": true, "problems": []
  },
  "scan": {
    "keys_listed": 1700, "keys_not_ids": 0, "with_sidecar": 550, "too_small": 1000, "too_large": 0,
    "probed": 150, "not_a_list": 20, "lists_seen": 130, "would_write": 0, "written": 129, "gone": 0,
    "lost": 1, "failed": 0, "objects_read": 410, "bytes_read": 9437184,
    "last_key": "ffff0000ffff0000ffff0000ffff0000ffff0000ffff0000ffff0000ffff0000",
    "finished": true, "problems": []
  },
  "audit": null
}
```

`backfill` is null when the run was the sample alone or the pass over the older manifests;
`scan` is present only with `--scope all-lists`; `old_manifests` only with
`--scope old-manifests`, with the counts of the section above, `older_than_minutes`,
`would_delete_bytes` and `deleted_bytes`, `last_key`, `finished` and the first 100 `failed`
objects in `problems`; `audit` is null when no sample was asked for. `would_write` counts in a dry run, `written` in an apply. `scan` has the counts of the section
above, `last_key` (the id of the last `cas/l/` key handled, for `--start-after`; null if none) and
`finished` (false when the scan stopped at `--limit-trees` or at a failed listing), and lists the
first 100 lost and failed lists in `problems`. `audit` has `seed` (the one used:
pass it back as `--audit-seed` to take the same sample again), `requested`, `live_packs` (the
packs the index holds live) and `written`.

## The live-key sample for `tierstore store audit --keys`

`--audit-keys-out <file>` writes a uniform random sample of the keys of the packs the pack index
holds **live** (a pack some blob row points at; a pack with no live blob is never in it), for
the audit of tierstore's design 10.8, which checks that those keys exist in the store.

- **File format**: UTF-8, one key per line, each line ended by `\n`, sorted by key, no blank
  lines. Fewer than `--audit-keys` live packs: all of them. No live pack: an empty file. The file
  is written beside the target, synced and renamed over it.
- **Sampling**: the rank of a key is the SHA-256 of the seed as 8 little-endian bytes followed by
  the key's bytes, and the sample is the `--audit-keys` keys of least rank, found in one pass
  over the index with memory for that many keys. The same seed over the same live keys gives the
  same sample; another seed gives another.
- **Consistency**: the sweep reads the index a page at a time while frontends write, so a pack
  recorded or retired during the sweep may or may not be in the sample. The audit treats a key
  it cannot find as a finding to look at, not as proof.

```text
kbf-l2-backfill ... --audit-keys-out /var/lib/kbf/audit-keys.txt --audit-keys 2000
tierstore store audit --keys /var/lib/kbf/audit-keys.txt ...
```

## Exit status

0: the run finished, or stopped at `--limit-trees`. Lost trees are status 0: read the report.
2: refused; the command line or a file it names is not acceptable (a usage error included), and
nothing was changed. 1: a call failed (the index, a file write), or any tree, scanned list or older manifest `failed`; the report
is still printed and written, and the sidecars written before the failure stay written.
