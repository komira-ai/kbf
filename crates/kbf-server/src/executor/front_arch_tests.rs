//! The architecture an action asks for (`ISA`, `Arch` or `arch`), read by the real frontend from
//! the action's platform and held by the preparation of its run against the hosts the executor's
//! jobs run on: an action no host of this executor can run is refused before anything of it is
//! minted or submitted, and one its hosts can run is placed there.

use std::sync::atomic::{AtomicUsize, Ordering};

use kbf_front::ActionLabel;

use super::*;
use crate::executor::metrics::Metrics;
use crate::executor::outcome::Settled;
use crate::executor::submit::{Booking, Prepared, Preparer, prepare};
use crate::executor::{Config, Ingest, Ingested, PackKey, PutDirRoots, UntrustedLimits, build_id};

/// The facts the real frontend read, handed to the preparation, and the run's tree.
struct Read(ActionFacts);

#[tonic::async_trait]
impl Inputs for Read {
    async fn action(
        &self,
        _: &Digest,
        _decoded: Option<&DecodedAction>,
    ) -> Result<ActionFacts, InputsError> {
        Ok(self.0.clone())
    }

    async fn tree(&self, _: RunId) -> Result<String, InputsError> {
        Ok("ab".repeat(32))
    }
}

/// A mint that counts the put directories it minted: a refused action mints none.
#[derive(Default)]
struct Counted(AtomicUsize);

#[tonic::async_trait]
impl Ingest for Counted {
    async fn mint(
        &self,
        run: RunId,
        _: &Digest,
        _: Duration,
        _: InputTree,
        _decoded: Option<&DecodedAction>,
    ) -> Result<PackKey, MintError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(PackKey::new(format!("cas/b/{}/aa-0", build_id(run))))
    }

    async fn ingest(&self, _: RunId, _: &PackKey, _: &Digest, _: &UntrustedLimits) -> Ingested {
        Ingested::Unavailable("not read here".to_owned())
    }
}

/// The properties of a platform, `(name, value)`, as a case of a table.
type Pairs = &'static [(&'static str, &'static str)];

/// Where a platform is sent: the Action's, or the Command's (a client of before REAPI 2.2).
#[derive(Clone, Copy, Debug)]
pub(super) enum In {
    Action,
    Command,
}

/// The run of an action of `platform` (sent `within`) on an executor whose Linux hosts are
/// `arch`: the job prepared, or the refusal, and how many put directories were minted for it.
#[allow(deprecated)] // The Command's platform, which older clients send.
pub(super) async fn run_of(
    arch: &str,
    platform: &[(&str, &str)],
    within: In,
) -> (Result<Prepared, Settled>, usize) {
    let rig = Rig::new();
    let digest = match within {
        In::Action => {
            rig.action(|action| action.platform = Some(props(platform)), |_| {})
                .await
        }
        In::Command => {
            rig.action(|_| {}, |command| command.platform = Some(props(platform)))
                .await
        }
    };
    let facts = rig.front.action(&digest, None).await.expect("facts");
    let cfg = Config {
        arch: arch.to_owned(),
        task_out: Some(PutDirRoots::new("/mnt/ts/put").expect("roots")),
        ..Config::new("front")
    };
    let inputs: Arc<dyn Inputs> = Arc::new(Read(facts));
    let counted = Arc::new(Counted::default());
    let ingest: Arc<dyn Ingest> = counted.clone();
    let metrics = Metrics::default();
    let ctx = Preparer {
        cfg: &cfg,
        inputs: &inputs,
        ingest: &ingest,
        metrics: &metrics,
        history: &crate::executor::time_limit::History::default(),
    };
    let run = RunId::new(OperationId(7), 8);
    let label = ActionLabel::default();
    let prepared = prepare(&ctx, run, (&digest, None, &label), Booking::Share).await;
    (prepared, counted.0.load(Ordering::SeqCst))
}

/// The refusal of an action that asks for `want` on an executor whose Linux hosts are `serves`.
fn no_linux_worker(want: &str, serves: &str) -> Settled {
    Settled::Invalid(format!(
        "no capable worker: the action's platform asks for an {want} host, and this executor \
         runs its Linux actions on {serves} hosts only (--executor-arch)"
    ))
}

/// Asserts that a Linux action that asks for an arm64 host (`ISA=arm-a64`, the property a Buck2
/// remote platform sends) on an executor whose hosts are x86_64 is refused as the caller's, no
/// capable worker, with the reason in full, and that no put directory is minted for it, so no
/// job is submitted and no result is stored under its key. Catches an action run on a host of
/// another architecture than it asked for, whose result would be cached under its key.
#[tokio::test]
async fn an_arm64_action_is_refused_by_an_executor_of_x86_64_hosts() {
    let platform = [("OSFamily", "Linux"), ("ISA", "arm-a64")];
    let (prepared, minted) = run_of("x86_64", &platform, In::Action).await;
    assert_eq!(
        prepared.map(|p| p.spec.constraints),
        Err(no_linux_worker("arm64", "x86_64"))
    );
    assert_eq!(minted, 0);
}

/// Asserts that every spelling of an architecture the executor's hosts are not, in the Action's
/// platform or the Command's, in any case of the name, by architecture or by ISA level, is
/// refused the same way, on an executor of either architecture, and mints nothing.
/// Catches a refusal that only knows one spelling (`ISA=arm-a64`) or one place (the Action), so
/// `Arch=aarch64`, an ISA level or an older client's Command platform still runs on the wrong
/// host.
#[tokio::test]
async fn every_spelling_of_another_architecture_is_refused() {
    let cases: [(&str, Pairs, In, &str); 8] = [
        ("x86_64", &[("Arch", "aarch64")], In::Action, "arm64"),
        ("x86_64", &[("isa", "ARM64")], In::Action, "arm64"),
        ("x86_64", &[("ISA", "armv8.2-a")], In::Action, "arm64"),
        ("x86_64", &[("arch", "arm64")], In::Action, "arm64"),
        ("x86_64", &[("ISA", "arm-a64")], In::Command, "arm64"),
        ("arm64", &[("ISA", "x86-64")], In::Action, "x86_64"),
        ("arm64", &[("Arch", "amd64")], In::Command, "x86_64"),
        ("arm64", &[("ISA", "x86-64-v3")], In::Action, "x86_64"),
    ];
    for (serves, platform, within, want) in cases {
        let (prepared, minted) = run_of(serves, platform, within).await;
        let refused = prepared.map(|p| p.spec.constraints);
        assert_eq!(
            refused,
            Err(no_linux_worker(want, serves)),
            "{serves} {platform:?} {within:?}"
        );
        assert_eq!(minted, 0, "{platform:?}");
    }
}

/// Asserts that an action whose architecture the executor's hosts are, named in any spelling or
/// by an ISA level of it, or not named at all, still runs: its job asks for a Linux host of the
/// executor's architecture and a put directory is minted for it.
/// Catches a check that refuses what the hosts can run (an ISA level, a lower-case name, the
/// arm64 executor's own arm64 actions) or an action that names no architecture.
#[tokio::test]
async fn an_action_of_the_hosts_architecture_or_of_none_runs_there() {
    let cases: [(&str, Pairs, In); 8] = [
        ("x86_64", &[], In::Action),
        ("x86_64", &[("OSFamily", "Linux")], In::Action),
        ("x86_64", &[("ISA", "x86-64")], In::Action),
        ("x86_64", &[("ISA", "x86-64-v3")], In::Action),
        ("x86_64", &[("arch", "x86_64")], In::Command),
        (
            "arm64",
            &[("OSFamily", "Linux"), ("ISA", "arm-a64")],
            In::Action,
        ),
        ("arm64", &[("Arch", "AArch64")], In::Command),
        ("arm64", &[], In::Action),
    ];
    for (serves, platform, within) in cases {
        let (prepared, minted) = run_of(serves, platform, within).await;
        let constraints = prepared
            .map(|p| p.spec.constraints)
            .unwrap_or_else(|refused| panic!("{serves} {platform:?}: {refused:?}"))
            .expect("constraints");
        assert_eq!(
            (constraints.os.as_str(), constraints.arch.as_str()),
            ("linux", serves),
            "{platform:?}"
        );
        assert_eq!(minted, 1, "{platform:?}");
    }
}

/// Asserts that a Mac action that asks for an x86_64 host is refused as no capable worker, since
/// every Mac is arm64, before the executor's Macs are even looked for, and mints nothing.
/// Catches a Mac action of another architecture sent to an arm64 Mac.
#[tokio::test]
async fn an_x86_64_mac_action_is_refused() {
    let platform = [("OSFamily", "Darwin"), ("ISA", "x86-64")];
    let (prepared, minted) = run_of("x86_64", &platform, In::Action).await;
    assert_eq!(
        prepared.map(|p| p.spec.constraints),
        Err(Settled::Invalid(
            "no capable worker: the action's platform asks for an x86_64 host, and this \
             executor runs its Mac actions on arm64 hosts only"
                .to_owned()
        ))
    );
    assert_eq!(minted, 0);
}
