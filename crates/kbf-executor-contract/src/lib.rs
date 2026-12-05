//! The black-box contract of kbf-server's executor (`kbf_server::executor::Executor`) against
//! the job service. The tests are the crate (`tests/contract`); this library holds nothing.
//!
//! What the contract holds: a fault the whole farm shares (no host with capacity, a token the
//! job service refuses) does not fail open operations by spending their attempts, and an
//! operation whose clients have all gone releases its host slot. The executor is driven only
//! through what the REAPI layer calls (`kbf_front::Dispatch`: submit, a ticket's stage, and
//! dropping the ticket when a client's stream is cut), and the job service is a stand-in on a
//! loopback port that speaks the service's gRPC API (`kbf_job_client::fake`), whose hosts the
//! tests move as the farm's would.
