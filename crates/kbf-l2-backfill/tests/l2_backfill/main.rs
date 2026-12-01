//! Behaviour tests of `kbf-l2-backfill`: its flags and what it refuses, the process and its exit
//! statuses, and runs of it over an in-memory store and pack index, the pass over the older
//! manifests among them.

mod audit;
mod flags;
mod old;
mod process;
mod runs;
mod scan;
mod support;
mod units;
