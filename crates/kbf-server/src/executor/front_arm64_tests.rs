//! A frontend that serves arm64 Linux actions too (`--executor-arm64-base-image`,
//! [`Front::with_arm64`]): such an action's `container-image` is held to the arm64 base image,
//! and its tree is written over the arm64 base tree; every other action is held to the base image
//! and written over the base tree, as on a frontend that serves none.

use std::sync::{Arc, OnceLock};

use kbf_front::action_tree::{BaseFacts, BaseTree};

use super::put_dir::{DirPrep, WALL, base};
use super::*;

/// The base environment of arm64 Linux actions.
const ARM64_IMAGE: &str = "docker://registry.test/app-arm64@sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

/// The root manifest of the arm64 base tree: one symlink, of another name than the base's.
const ARM64_ROOT: &[u8] =
    br#"{"v":1,"children":[{"name":"lib","kind":"symlink","target":"usr/lib"}]}"#;

/// The properties of a platform.
type Pairs = &'static [(&'static str, &'static str)];

/// The platform of an arm64 Linux action.
const ARM64: &[(&str, &str)] = &[("OSFamily", "Linux"), ("ISA", "arm-a64")];

/// The platform of an x86_64 Linux action.
const X86_64: &[(&str, &str)] = &[("OSFamily", "Linux"), ("ISA", "x86-64")];

/// The platform of an arm64 Mac action.
const MAC: &[(&str, &str)] = &[("OSFamily", "Darwin"), ("ISA", "arm-a64")];

/// The arm64 base tree: one symlink.
fn arm64_base() -> BaseTree {
    let facts = BaseFacts {
        entries: 1,
        depth: 1,
    };
    BaseTree::new(ARM64_ROOT, facts).expect("a base")
}

/// A rig in put-directory mode with the base tree published, serving arm64 Linux actions with
/// [`ARM64_IMAGE`] and the arm64 base tree, published when `published`.
fn rig_arm64(published: bool) -> Rig {
    let prepare = DirPrep::new(None, 7_200);
    let slot = Arc::new(OnceLock::new());
    slot.set(base()).expect("set once");
    let tree = Arc::new(OnceLock::new());
    if published {
        tree.set(arm64_base()).expect("set once");
    }
    let dirs = Arc::clone(&prepare);
    let rig = Rig::over(prepare, move |packs, backend| {
        dirs.set_backend(backend.clone());
        PutDirParts::new(packs, backend, slot)
    });
    let arm64 = Arm64Base {
        image: ImageRef::parse(ARM64_IMAGE).expect("an image"),
        tree,
    };
    Rig {
        front: rig.front.with_arm64(Some(arm64)),
        ..rig
    }
}

/// An Action of `platform` (plus `container-image` when `image` names one) whose input root
/// holds one file and whose Command declares one output.
async fn action_of(rig: &Rig, platform: &[(&str, &str)], image: Option<&str>) -> Digest {
    let file = rig.store(&reapi::Command::default()).await;
    let root = rig
        .store(&Directory {
            files: vec![FileNode {
                name: "input".to_owned(),
                digest: Some(wire(&file)),
                ..FileNode::default()
            }],
            ..Directory::default()
        })
        .await;
    let image = image.map(|image| ("container-image", image));
    let pairs: Vec<(&str, &str)> = platform.iter().copied().chain(image).collect();
    let platform = props(&pairs);
    rig.action(
        |a| {
            a.input_root_digest = Some(wire(&root));
            a.platform = Some(platform);
        },
        |c| c.output_paths = vec!["out".to_owned()],
    )
    .await
}

/// The root manifest of the action tree the run `run` of `action` is minted, as the store
/// holds it.
async fn root_of(rig: &Rig, run: RunId, action: &Digest) -> String {
    let minted = rig
        .front
        .mint(run, action, WALL, InputTree::Manifests, None);
    minted.await.expect("a dir");
    rig.front.stored(run).await.expect("stored");
    let tree = rig.front.tree(run).await.expect("a tree");
    let key = ObjectKey::new(format!("cas/l/{tree}")).expect("a key");
    let len = rig.store.len(&key).await.expect("asked").expect("held");
    let range = ByteRange::new(0, len).expect("a range");
    let bytes = rig.store.get_range(&key, range).await.expect("read");
    String::from_utf8(bytes.to_vec()).expect("text")
}

/// Asserts that a frontend that serves arm64 writes the tree of an arm64 Linux action over the
/// arm64 base tree (its root holds the arm64 base's entry and not the base's), and the tree of an
/// x86_64 Linux action, of an action that names no architecture and of an arm64 Mac action over
/// the base tree (its root holds the base's entry and not the arm64 base's).
/// Catches an arm64 job given the x86_64 base tree (whose task tool and files are of the other
/// architecture), or any other job given the arm64 one.
#[tokio::test]
async fn an_arm64_linux_action_is_written_over_the_arm64_base_and_every_other_over_the_base() {
    let rig = rig_arm64(true);
    let cases: [(Pairs, &str, &str); 4] = [
        (ARM64, "usr/lib", "usr/bin"),
        (X86_64, "usr/bin", "usr/lib"),
        (&[], "usr/bin", "usr/lib"),
        (MAC, "usr/bin", "usr/lib"),
    ];
    for (n, (platform, holds, lacks)) in (1..).zip(cases) {
        let action = action_of(&rig, platform, None).await;
        let root = root_of(&rig, RunId::new(OperationId(7), n), &action).await;
        assert!(root.contains(holds), "{platform:?}: {root}");
        assert!(!root.contains(lacks), "{platform:?}: {root}");
    }
}

/// Asserts that while the arm64 base tree is not published, an arm64 Linux action's run is the
/// farm's to retry (no tree can be written), and an x86_64 action's, whose base is published,
/// is minted.
/// Catches an arm64 tree written over the base tree while its own is missing.
#[tokio::test]
async fn an_arm64_action_waits_for_the_arm64_base_tree_and_no_other() {
    let rig = rig_arm64(false);
    let arm64 = action_of(&rig, ARM64, None).await;
    let refused = (rig.front)
        .mint(lease(), &arm64, WALL, InputTree::Manifests, None)
        .await;
    assert!(
        matches!(&refused, Err(MintError::Unavailable(why)) if why.contains("base tree")),
        "{refused:?}"
    );

    let x86_64 = action_of(&rig, X86_64, None).await;
    let run = RunId::new(OperationId(8), 1);
    let minted = rig
        .front
        .mint(run, &x86_64, WALL, InputTree::Manifests, None);
    minted.await.expect("a dir");
}

/// Asserts that the mint of a frontend that serves arm64 answers an action whose facts cannot be
/// had as the facts are: an Action the CAS does not hold is the farm's (unavailable), and an
/// action whose image the facts refuse (an arm64 action that names the x86_64 base) is the
/// caller's (refused), with nothing minted.
/// Catches a mint that writes a tree over a base it could not choose.
#[tokio::test]
async fn a_mint_whose_facts_cannot_be_had_is_answered_as_the_facts_are() {
    let rig = rig_arm64(true);
    let unheld = (rig.front)
        .mint(lease(), &action_digest(), WALL, InputTree::Manifests, None)
        .await;
    assert!(
        matches!(&unheld, Err(MintError::Unavailable(why)) if why.contains("could not be read")),
        "{unheld:?}"
    );

    let refused_image = action_of(&rig, ARM64, Some(IMAGE)).await;
    let run = RunId::new(OperationId(8), 2);
    let refused = (rig.front)
        .mint(run, &refused_image, WALL, InputTree::Manifests, None)
        .await;
    assert!(
        matches!(&refused, Err(MintError::Refused(why)) if why.contains("arm64 actions")),
        "{refused:?}"
    );
    assert!(rig.front.tree(run).await.is_err());
}

/// The refusal of an action whose `container-image` is `named`, on a frontend whose base is
/// [`IMAGE`]: today's wording, word for word.
fn not_the_base(named: &str) -> InputsError {
    let named = ImageRef::parse(named).expect("an image");
    let base = ImageRef::parse(IMAGE).expect("an image");
    let kbf = ImageRef::parse(&format!("docker://{KBF_IMAGE}")).expect("an image");
    InputsError::Invalid(format!(
        "the action's container-image {named} is not the base environment this executor \
         serves, {base} (runs are launched from the kbf image {kbf}, which is built from it): \
         name the served base, or none"
    ))
}

/// Asserts which `container-image` each action of a frontend that serves arm64 may name: an
/// arm64 Linux action the arm64 base image or none, and not the x86_64 base image (refused as the
/// caller's, naming the arm64 base and its flag in full); an x86_64 Linux action, one that names
/// no architecture and an arm64 Mac action the base image or none, and not the arm64 base image
/// (refused in today's words); and that a frontend that serves no arm64 holds every action to the
/// base image as before, an arm64 action naming it included (its architecture is refused later,
/// by the run).
/// Catches an arm64 job run in the x86_64 base environment, an x86_64 one in the arm64 one, or a
/// refusal that changed for the frontends that serve no arm64.
#[tokio::test]
async fn each_action_is_held_to_the_base_image_of_its_architecture() {
    let rig = rig_arm64(true);
    let arm64_image = ImageRef::parse(ARM64_IMAGE).expect("an image");
    let named = ImageRef::parse(IMAGE).expect("an image");
    let refused_arm64 = InputsError::Invalid(format!(
        "the action's container-image {named} is not the base environment this executor serves \
         arm64 actions, {arm64_image} (--executor-arm64-base-image): name the served base, or \
         none"
    ));
    let cases: [(Pairs, Option<&str>, Option<InputsError>); 9] = [
        (ARM64, Some(ARM64_IMAGE), None),
        (ARM64, None, None),
        (ARM64, Some(IMAGE), Some(refused_arm64)),
        (X86_64, Some(IMAGE), None),
        (X86_64, Some(ARM64_IMAGE), Some(not_the_base(ARM64_IMAGE))),
        (&[], Some(IMAGE), None),
        (&[], Some(ARM64_IMAGE), Some(not_the_base(ARM64_IMAGE))),
        (MAC, Some(IMAGE), None),
        (MAC, Some(ARM64_IMAGE), Some(not_the_base(ARM64_IMAGE))),
    ];
    for (platform, image, refused) in cases {
        let action = action_of(&rig, platform, image).await;
        let facts = rig.front.action(&action, None).await;
        assert_eq!(facts.err(), refused, "{platform:?} {image:?}");
    }

    let none = Rig::new();
    let arm64 = action_of(&none, ARM64, Some(IMAGE)).await;
    assert!(none.front.action(&arm64, None).await.is_ok());
    let other = action_of(&none, ARM64, Some(ARM64_IMAGE)).await;
    let facts = none.front.action(&other, None).await;
    assert_eq!(facts.err(), Some(not_the_base(ARM64_IMAGE)));
}

/// An Action of `platform` stored with its Command, as an Execute decoded them: its digest, and
/// the decoded Action and Command.
async fn decoded_of(rig: &Rig, platform: &[(&str, &str)]) -> (Digest, Arc<DecodedAction>) {
    let command = Command {
        output_paths: vec!["out".to_owned()],
        ..Command::default()
    };
    let action = Action {
        command_digest: Some(wire(&rig.store(&command).await)),
        platform: Some(props(platform)),
        ..Action::default()
    };
    let digest = wire(&rig.store(&action).await);
    (digest, Arc::new(DecodedAction { action, command }))
}

/// Asserts that a tree started ahead of its run ([`Ingest::start_tree`]) is written over the base
/// tree of its action's architecture too: while only the base tree is published, an arm64 Linux
/// action's tree is not started (its arm64 base is missing), and an x86_64 action's is.
/// Catches a tree started ahead of an arm64 run written over the x86_64 base tree, which the
/// run's mint would then take as its own.
#[tokio::test]
async fn a_tree_started_ahead_of_its_run_waits_for_the_base_of_its_architecture() {
    let rig = rig_arm64(false);
    let under_way = |action: &Digest| {
        let action = cas_digest(action).expect("a digest");
        let earlies = rig.front.earlies.lock();
        let earlies = earlies.unwrap_or_else(PoisonError::into_inner);
        earlies.contains_key(&(action, InputTree::Manifests))
    };
    for (platform, started) in [(ARM64, false), (X86_64, true)] {
        let (digest, decoded) = decoded_of(&rig, platform).await;
        let (_said, finding) = kbf_front::inputs_held();
        rig.front
            .start_tree(&digest, decoded, InputTree::Manifests, finding);
        assert_eq!(under_way(&digest), started, "{platform:?}");
    }
}
