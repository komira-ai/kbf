//! The job service as `/readyz` asks about it (a frontend with no storage node, whose only other
//! dependency is the state store).

use std::time::Duration;

use futures::future::BoxFuture;
use kbf_job_client::Client;

use super::api::{Api, answered};
use super::class::RunClass;
use crate::health::Probe;

/// The job id the probe reads. No job has it, so the service answers "no such job" from its own
/// index and the call writes nothing.
const PROBE_JOB: &str = "kbf-readyz-probe";

/// One read of [`PROBE_JOB`] with the client of each class that has its own credential, in
/// turn: the check succeeds when the job service answers each about it, whatever it says (see
/// [`answered`]), and fails at the first call that does not reach the service, is not answered
/// within the limit, or that the service will not serve at all (a revoked token), naming that
/// client's class.
pub struct ServiceProbe {
    clients: Vec<(RunClass, Client)>,
    limit: Duration,
}

impl ServiceProbe {
    pub(super) const fn new(clients: Vec<(RunClass, Client)>, limit: Duration) -> Self {
        Self { clients, limit }
    }
}

impl Probe for ServiceProbe {
    fn probe(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            for (class, client) in &self.clients {
                let api = Api {
                    client,
                    limit: self.limit,
                };
                let answer = api.get_job(PROBE_JOB).await;
                if !answered(&answer) {
                    return Err(format!(
                        "the job service did not answer a read of a job by the {} class's \
                         client: {}",
                        class.name(),
                        answer.err().map_or_else(String::new, |e| e.to_string())
                    ));
                }
            }
            Ok(())
        })
    }
}
