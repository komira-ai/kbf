//! The black-box contract of kbf-server's executor against a stand-in job service.
//!
//! The contract: a fault the whole farm shares (no host with capacity, a token the job service
//! refuses) does not fail the open operations by spending their attempts, and an operation every
//! client has abandoned releases its host slot.
//!
//! - E1 (`shared_fault`): eight open operations through a shared fault; checked after each poll
//!   that none is answered or spends an attempt, and that all are answered once it ends.
//! - E2 (`abandoned`): actions cut and executed again fifty times; checked after each poll that
//!   each action holds at most one host slot, and that an abandoned operation releases it.
//!
//! The executor is the real one, built as the frontend builds it and driven through the
//! interface the REAPI layer calls; the job service is a stand-in speaking its gRPC API on a
//! loopback port (`rig`). No other service of ours runs. Time is tokio's paused clock, moved a
//! poll at a time; no assertion reads a clock.

mod abandoned;
mod rig;
mod shared_fault;
