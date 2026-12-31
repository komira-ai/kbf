//! The facts of an action ([`Inputs::action`] of [`Front`]): from the Action and the Command the
//! Execute that opened the operation decoded, or read from the CAS; remembered by the action's
//! digest. The module docs of `front.rs` say what they are. An arm64 Linux action of a frontend
//! that serves them ([`Front::with_arm64`]) is held to the arm64 base image, and its tree is
//! written over the arm64 base tree; every other action, to the base and over the base tree.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kbf_caps::Arch;
use kbf_front::action_tree::BaseTree;
use kbf_front::{DecodedAction, Described, Lease};
use kbf_proto::reapi::{self, Action, Command, Digest};
use kbf_types::ImageRef;

use super::{Front, cas_digest};
use crate::action_usage::Shape;
use crate::executor::arch;
use crate::executor::fuse;
use crate::executor::mac::System;
use crate::executor::size_class::SizeClass;
use crate::executor::task::RunId;
use crate::executor::traits::{ActionFacts, Inputs, InputsError, MintError};

/// The name of the platform property that names the image.
const IMAGE_PROPERTY: &str = "container-image";

#[tonic::async_trait]
impl Inputs for Front {
    async fn action(
        &self,
        action: &Digest,
        decoded: Option<&DecodedAction>,
    ) -> Result<ActionFacts, InputsError> {
        let key = (action.hash.clone(), action.size_bytes);
        let remembered = self.facts().get(&key);
        if let Some(facts) = remembered {
            return Ok(facts);
        }
        let facts = match decoded {
            Some(decoded) => self.facts_of(&decoded.action, &decoded.command)?,
            None => self.read_facts(action).await?,
        };
        self.facts().put(key, facts.clone());
        Ok(facts)
    }

    async fn tree(&self, run: RunId) -> Result<String, InputsError> {
        let parked = self.parked().remove(&run);
        parked
            .map(|parked| parked.tree)
            .ok_or_else(|| InputsError::Unavailable(format!("no tree was written for {run}")))
    }
}

impl Front {
    /// The facts of `action`, read from the CAS.
    async fn read_facts(&self, action: &Digest) -> Result<ActionFacts, InputsError> {
        let digest = cas_digest(action).map_err(InputsError::Invalid)?;
        let action: Action = self.read("action", &digest).await?;
        let command = action
            .command_digest
            .as_ref()
            .ok_or_else(|| InputsError::Invalid("the action names no command".to_owned()))?;
        let command = cas_digest(command).map_err(InputsError::Invalid)?;
        let command: Command = self.read("command", &command).await?;
        self.facts_of(&action, &command)
    }

    /// The facts of the Action `action`, whose Command is `command`.
    pub(super) fn facts_of(
        &self,
        action: &Action,
        command: &Command,
    ) -> Result<ActionFacts, InputsError> {
        let platform = platform_of(action, command);
        // An arm64 Linux action of a frontend that serves them names the arm64 base, if any.
        let arm64 = (self.arm64.as_ref()).filter(|_| {
            System::of(platform) == Ok(System::Linux)
                && arch::requested(platform) == Some(Arch::Arm64)
        });
        match arm64 {
            Some(arm64) => check_base(platform, &arm64.image, None)?,
            None => check_base(platform, &self.base_image, Some(&self.kbf_image))?,
        }
        let timeout = timeout_of(action)?;
        let system = System::of(platform).map_err(InputsError::Invalid)?;
        let arch = arch::requested(platform);
        let vm = vm_of(platform)?;
        let fuse_device = fuse::requested(platform).map_err(InputsError::Invalid)?;
        // The target and kind of the action, read from its argv and output paths.
        let described = Described::of(command.clone());
        let shape = Shape::of(&described.arguments, &described.outputs);
        Ok(ActionFacts {
            image: self.kbf_image.to_string(),
            timeout,
            system,
            arch,
            vm,
            fuse_device,
            size_class: SizeClass::of_action(&shape),
        })
    }

    /// The base tree the action tree of an action of `facts` is written over: the arm64 base
    /// tree for an arm64 Linux action when this frontend serves them, else the base tree.
    pub(super) fn base_of(&self, facts: &ActionFacts) -> &Arc<OnceLock<BaseTree>> {
        match (&self.arm64, &facts.system, facts.arch) {
            (Some(arm64), System::Linux, Some(Arch::Arm64)) => &arm64.tree,
            _ => &self.base,
        }
    }

    /// [`Front::base_of`] the action `action`, whose facts are read only when this frontend
    /// serves arm64 actions (remembered: the preparation of the run read them already), so a
    /// frontend that serves none reads nothing more than before.
    pub(super) async fn base_for(
        &self,
        action: &Digest,
        decoded: Option<&DecodedAction>,
    ) -> Result<Arc<OnceLock<BaseTree>>, MintError> {
        if self.arm64.is_none() {
            return Ok(Arc::clone(&self.base));
        }
        let facts = Inputs::action(self, action, decoded).await;
        let facts = facts.map_err(|e| match e {
            InputsError::Invalid(why) => MintError::Refused(why),
            InputsError::Unavailable(why) => MintError::Unavailable(why),
        })?;
        Ok(Arc::clone(self.base_of(&facts)))
    }
}

/// Refuses an action whose `container-image` is not the base environment `base` this executor
/// serves it: the base, launched from the kbf image `kbf` built from it, or the arm64 base for an
/// arm64 Linux action (`kbf` `None`). The property is read from the Action's platform or else the
/// Command's; one that names none means the base. Only the manifest digest is compared: two
/// spellings of one digest are one image. The refusal names both images, and the kbf image the
/// run would use or the arm64 base's flag.
fn check_base(
    platform: Option<&reapi::Platform>,
    base: &ImageRef,
    kbf: Option<&ImageRef>,
) -> Result<(), InputsError> {
    let named = platform
        .and_then(|p| p.properties.iter().find(|p| p.name == IMAGE_PROPERTY))
        .map(|p| p.value.as_str());
    let Some(value) = named else {
        return Ok(());
    };
    let image = ImageRef::parse(value).map_err(|e| InputsError::Invalid(e.to_string()))?;
    let served = match kbf {
        Some(kbf) => {
            format!(", {base} (runs are launched from the kbf image {kbf}, which is built from it)")
        }
        None => format!(" arm64 actions, {base} (--executor-arm64-base-image)"),
    };
    match image.digest() == base.digest() {
        true => Ok(()),
        false => Err(InputsError::Invalid(format!(
            "the action's {IMAGE_PROPERTY} {image} is not the base environment this executor \
             serves{served}: name the served base, or none"
        ))),
    }
}

/// The VM `platform` books when its lease is `vm` ([`Lease::of`], the rule the front checked
/// the Execute by), else `None`. A lease the rule refuses is the caller's.
fn vm_of(platform: Option<&reapi::Platform>) -> Result<Option<kbf_front::VmLease>, InputsError> {
    let properties = platform.map_or(&[][..], |p| p.properties.as_slice());
    match Lease::of(properties) {
        Ok(Lease::Vm(vm)) => Ok(Some(vm)),
        Ok(Lease::Action | Lease::WholeMachine) => Ok(None),
        Err(refused) => Err(InputsError::Invalid(refused.to_string())),
    }
}

/// The platform of `action` if it names any property, or else of its `command`: as `kbf-front`
/// reads it (`kbf-front`'s `execution.rs`), so the system the executor runs an action on is the
/// one `kbf-front` read for it.
// The Command's platform is deprecated in REAPI 2.2 in favour of the Action's, and clients that
// predate it still send only the Command's: both are read, the Action's first.
#[allow(deprecated)]
fn platform_of<'a>(action: &'a Action, command: &'a Command) -> Option<&'a reapi::Platform> {
    action
        .platform
        .as_ref()
        .filter(|p| !p.properties.is_empty())
        .or(command.platform.as_ref())
}

/// The action's timeout; none if it names none or zero.
fn timeout_of(action: &Action) -> Result<Option<Duration>, InputsError> {
    let Some(timeout) = &action.timeout else {
        return Ok(None);
    };
    let (Ok(seconds), Ok(nanos)) = (u64::try_from(timeout.seconds), u32::try_from(timeout.nanos))
    else {
        return Err(InputsError::Invalid(
            "the action's timeout is negative".to_owned(),
        ));
    };
    let timeout = Duration::new(seconds, nanos);
    Ok((!timeout.is_zero()).then_some(timeout))
}
