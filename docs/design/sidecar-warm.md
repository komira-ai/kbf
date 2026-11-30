# The L2 sidecar on fast storage when it is written

Status: built (`--sidecar-warm-endpoint`). Off until an operator sets the flags, see
"Turning it on".

## The problem

A job's mount `Prepare` reads its tree's L2 sidecar `cas/l2/<id>` (0.55-2 MB, one chunk) through
its node's tierstore cache. The frontend writes the sidecar to the store and never through a node,
so no node's cache holds a fresh sidecar. Every `Prepare` misses, and its `sidecar` step is a GET of
the cold store.

Measured (komira-ai/tierstore#670, read-only, the six Linux nodes on tierstore 0.3.223):

| what | measured |
|---|---|
| `tierstore_prepare_step_seconds{step="sidecar"}` | p50 32-42 ms, mean 42-48 ms on four of the nodes |
| cache hits of those reads | 2-3 per node against 228-309 misses |
| one GET of a sidecar from the filer | 28-86 ms on a first read, 12-90 ms on a second |
| 4 ranged GETs in parallel instead | 108-407 ms: slower |

The target is a mount p50 of at most 20 ms and a p90 of at most 50 ms, within a job start of about
200 ms. The sidecar step alone is twice the p50 target.

## Where the 28-86 ms goes (inferred)

- **The wire is not it.** 0.55-2 MB at 10 GbE (the nodes' design figure; no `ethtool` measurement
  exists) is 0.4-1.6 ms.
- **The disk is mostly not it.** The store's volume servers sit on two SMR drives per node, but in
  t10b (tierstore `docs/measurements/2026-11-t10b.md`) the ten drives together read 0.1-23 MiB/s
  while clients read 12-17 GiB per run. About 190 GB of page cache per node served nearly every
  read. A sidecar written minutes before a job is very likely still in that page cache.
- **The path is.** The frontend's own GET to the store has a p50 of 3.9 ms
  ([one-file-action-tree.md](one-file-action-tree.md), 4.7, measured). The same GET from a build
  node under its jobs is 28-86 ms. It passes through a node with a load of 3-13 (t10b) to 44-304
  (T0) on 88 CPUs, its filer, its S3 gateway and a volume server on another node.

Only a read that never leaves the node escapes that path.

## The options, with numbers

Estimates are inferred from the figures above; none is measured yet.

| option | the `sidecar` step after | cold-store cost per tree | other cost | repositories |
|---|---|---|---|---|
| (a) SeaweedFS `ssd` disk type for `cas/l2/` | 15-35 ms if the volume read is the cost; about unchanged if the page cache already serves it. The node, filer and gateway path stays. | none | needs an SSD volume, which no node has (below) | none in code; the store's own config |
| (b) the frontend PUTs each sidecar through every node's front | 1-5 ms on every node | 5 more PUTs, each kept twice (replication `001`): up to 20 MB written per tree, against 4 MB today | nodes need `write_through = true`, a writing upstream key, and plain replacing PUTs: a create-only PUT of a key the store has is answered 412 and keeps no copy, so only the first node would keep one | kbf, and every node's config and key |
| **(b') the frontend asks every node's front for the sidecar's first byte (built)** | **1-5 ms on every node** | 1 read per node, very likely from the page cache. No write | 1 byte per node to the frontend; 0.55-2 MB of cache per node per tree, evicted least recently used | kbf; the nodes take a read key |
| (c) the job service asks the placed host to fetch at placement | 1-5 ms only when the head start covers the GET. Uncontended, delivery plus the agent's queue is about 23 ms p50 against a 28-86 ms GET, so 5-60 ms stays exposed. Under load, 140-210 ms: hidden | 1 read per job | a new tierstore call (the hydrate calls were removed, and a create-tree call is not planned), new job service wire, an agent release | jobscheduler, tierstore |

**Why not (a).** Every node has one 1 TB SATA SSD. It holds the root file system, the tierstore
cache's loop image and the jobs, has no free space, and was the busy device under load (util p99
93-97%, t10b). No SSD is left to give a volume server.

A path rule `-disk=ssd` with no `ssd` volume anywhere would also leave the store no volume to put
new `cas/l2/` objects in, so the frontend's sidecar writes would fail. No repository declares the
store's deployment, so a held script would have no tested home.

Even with an SSD, (a) removes only the volume read, which the page cache mostly serves already.

**Why not (b).** It reaches the same cache as (b'), but through writes. It needs every node to
write the store with a key that can replace objects, and it multiplies the store's writes by six.

**Why not (c).** It hides the read rather than removing it, and it only hides it when the host is
busy. It needs changes in two other repositories, and an API of a kind the owner has declined
before. It also stays behind the agent's own queue (komira-ai/jobscheduler#1147 sends `Prepare`
earlier, which helps the busy case for every option).

## What (b') does

Once the frontend has stored a sidecar, whether by dual emission, the fill or the miss path, it
asks each node named by `--sidecar-warm-endpoint` for byte 0 of `cas/l2/<id>`. The request is a
ranged GET, signed with the key of `--sidecar-warm-credentials-file`.

A node whose cache does not hold the object reads only that byte from the store. Once the byte has
arrived, it fills the whole object (at most `local_cache.whole_fill_limit`, 64 MiB) in the
background. The fill ends even though the frontend has gone (tierstore `docs/operations.md`, the
build node's cache). The `Prepare` of a job placed there later finds the sidecar in the cache, one
open of a local file.

Code: `kbf-front`'s `action_tree::warm` (the asks, their bound and counts), `Sidecars::with_warm`
(asked after each sidecar written), `Packs::with_sidecar_warm`, and `kbf-server`'s
`pack_flags::warm` (the two flags).

**The bound.**
- The frontend holds at most 32 asks in flight per node. Each is one connection and one byte. An
  ask past that is dropped and counted, so a slow or dead node holds only its own asks.
- An ask that does not connect in 2 s or is not answered in 10 s is a failure.
- What a node keeps is the node's to bound: its cache budget (185 GiB on today's nodes), its fill
  permits, and its eviction. A node with no fill free answers the byte and keeps nothing; its job
  reads the store as before.
- Per tree this is at most one sidecar (0.55-2 MB) in each node's cache. About five of six copies
  are never read, because a job runs on one node. They are the least recently used entries, so
  they are the first evicted.

**Failure modes.** None fails or slows the tree's write. The asks run on tasks of their own, after
the sidecar is stored.
- A node down or refusing the key: counted `failed` for that node. Its jobs read the store as
  today.
- A node over its bound: counted `dropped`.
- A node whose policy does not keep `cas/l2/`: it answers the byte, keeps nothing, and its
  `sidecar` step is unchanged. The node's `tierstore_cache_hits_total` shows it.
- A sidecar read before its fill ends (a job placed within tens of ms of the write, which the
  capacity queue's p50 of 54-286 s makes rare): a miss, as today.

**What does not change.** The sidecar's bytes, key and write; the tree list; the store's writes;
`Prepare`. Without the flags, no node is asked and nothing new is rendered.

## Turning it on (the owner's step)

The frontend's flags and the nodes' config are farm configuration, not code. One held step does
it. Before it:
1. Each node's tierstore must keep `cas/l2/` (a `[[policy]]` with `cache = true` over it). The 2-3
   sidecar hits per node in komira-ai/tierstore#670 suggest it already does.
2. Each node's S3 front must listen on an address the frontend's host reaches, not only on
   loopback.
3. Each node must take a read-only key for the bucket. That key, and not the packs' key, goes in
   `--sidecar-warm-credentials-file`.

Then set `sidecar-warm-endpoint` (one per node) and `sidecar-warm-credentials-file` in the
`[packs]` table of the frontend's `kbf.toml`.

## Measuring it

Take two `/metricz` snapshots per node, twenty minutes apart, before and after the flags are on.
Diff:
- `tierstore_prepare_step_seconds_bucket{step="sidecar"}`: p50 and p90 from the bucket counts.
- `tierstore_prepare_seconds`: the whole preparation.
- `tierstore_cache_hits_total` and `tierstore_cache_misses_total`.

On the frontend, read `kbf_l2_sidecar_warms_total{endpoint,result}`: every node `answered`, none
`failed`.

Expected (inferred): the `sidecar` step falls from p50 32-42 ms to under 5 ms (the 1, 2 and 5 ms
buckets). Preparation p50 falls by about 30-40 ms. Hits per node rise from 2-3 to about one per
`Prepare`.

## The slowest node's 2x

One node's `Prepare` was about twice the others'. A later snapshot, not reproduced here, put its
sidecar step at 109 ms and its parse at 37 ms, against about 45 ms and 12 ms elsewhere. The metrics
in komira-ai/tierstore#670 (measured) show:

- **Medians.** Its medians were the others' (sidecar 40 ms, parse 9 ms, place 19 ms), so the 2x is
  all tail.
- **The tail.** 9 of 310 sidecar reads took over 0.5 s, 7 of them over 1 s, and 3 of 310 parses
  took over 1 s. These fell in the same events as one getattr of 10-30 s, 17 mount reads over 10 s
  (0 or 1 on the other nodes) and cold opens with a mean of 7.5 s.
- **Ruled out by its own metrics.** Tierstore's CPU was lower per `Prepare` than elsewhere.
  Evictions, upstream errors, queued reads and turn waits were all zero, and every node missed
  every sidecar.
- **It moved.** Twenty minutes later its parse was normal (11.4 ms mean), and another node was the
  worst.

Parse is CPU work plus the staged write of the tree's image to the cache volume. A slow parse in
the same event as a slow GET of the store and a 10-30 s FUSE getattr points at the host's I/O, not
at tierstore's code.

**The likely mechanism.** It is inferred, and a host read must confirm it. On every node the cache
volume is xfs on a loop device over an image file on the root SATA SSD. T0 measured that loop
device stalling four buffered writers for more than 20 s (tierstore
`docs/design/fetch-cache-serve.md`, measured facts and section 11). The same SSD carries the root
file system and the jobs, and was at util p99 93-97% under load. The parse's image write, the
sidecar's cache copy and the FUSE reads all go through that loop device.

A burst of job writes on one node stalls all three together. The node with the heaviest job I/O in
a window is the slowest node of that window, which is why the 2x moved between nodes.

**What this change does for it.** The warm takes the sidecar's cold-store GET out of the step.
With the cache filled at write time, the step is a local open. The parse's write to the loop
device stays. Its fix is the one tierstore's design already calls required: the cache on a
partition of its own, not a loop device (fetch-cache-serve.md section 11; parked with the storage
tier work).

**What would confirm it.** Read on that node, during a window with tail events:
- `/proc/pressure/io` and `iostat -x` of the root SSD and the loop device;
- the dirty and writeback figures in `/proc/meminfo`.

Tierstore exports no I/O pressure metric, so the node's own metrics cannot settle it.
