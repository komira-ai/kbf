//! An action that asks for the FUSE device (`fuse-device=true`), through the executor and the job
//! service: the job the service is asked to run asks for `Constraints.fuse_device`, and a job of
//! an action that does not ask is the job it was before.

use std::time::Duration;

use js_proto::v1::{Constraints, ExecMode};
use kbf_server::executor::{ActionFacts, System};

use crate::rig::{HOST, IMAGE, Rig, built_class, locked};

/// The constraints of the job the job service takes for a Linux action whose facts ask for the
/// FUSE device as `fuse_device` says.
async fn submitted(fuse_device: bool) -> Constraints {
    let rig = Rig::start(&[HOST], |_| {}).await;
    *locked(&rig.inputs.facts) = Ok(ActionFacts {
        image: IMAGE.to_owned(),
        timeout: Some(Duration::from_secs(60)),
        system: System::Linux,
        arch: None,
        vm: None,
        fuse_device,
        size_class: built_class(),
    });
    let _caller = rig.submit(1);
    let job = rig.first_job(1).await;
    job.spec.constraints.expect("constraints")
}

/// Asserts that the job of an action that asks for the FUSE device is submitted to, and taken
/// by, the job service with `fuse_device` set, and that the job of one that does not has it
/// unset; and that nothing else of the two jobs' constraints differs (Linux, in a container).
/// Catches a request for the device that the job never carries, so the action runs without
/// `/dev/fuse`, the device given to every job, and a job that asks for it losing its other
/// constraints.
#[tokio::test]
async fn the_job_of_an_action_that_asks_for_the_fuse_device_asks_the_job_service_for_it() {
    let asks = submitted(true).await;
    let plain = submitted(false).await;
    assert!(asks.fuse_device);
    assert!(!plain.fuse_device);
    assert_eq!(
        Constraints {
            fuse_device: false,
            ..asks
        },
        plain
    );
    assert_eq!(plain.os, "linux");
    assert_eq!(plain.exec(), ExecMode::Container);
}
