//! What a VM job runs and mounts: the job of an action that books a VM (`kbf-lease=vm`) makes the
//! request a Mac job makes for its tree and its put directory, and names the one file it writes
//! as its output (jobscheduler's `docs/design/vm-leases-linux.md`, section 9).
//!
//! - **No image and no layer**: the guest image (`vm.image`) is the whole root.
//! - **Two mounts**, each below the guest's working directory `/work`: the action tree,
//!   read-only, at [`TREE_TARGET`], from tierstore's mount provider given the key of the tree's
//!   tree list, as a Mac job's tree is; and the put directory `<mp>/put/cas/b/<run>/<nonce>`,
//!   read-write and `no_exec`, at [`MAC_OUT_TARGET`] ([`vm_mounts`]). The job service gives the
//!   guest the tree on an inputs disk of its own, and never gives it the put directory: the guest
//!   writes on its outputs disk, through a bind at the put mount's target. The tree is not
//!   `no_exec`: the program the guest runs is in it.
//! - **The program** is the task tool of the tree's base tree ([`vm_command`]), with the Mac
//!   job's flags ([`mac_argv`](crate::executor::mac::mac_argv)): it copies the inputs out of the
//!   tree into `/work/kbf-work`, runs the Command there, and writes its one object, `pack`, into
//!   `/work/.kbf-out`.
//! - **One output**, that `pack` ([`vm_outputs`]): after the guest has exited, the job service
//!   copies it into the put directory under the same name, and only then answers the job's end.
//!   So the frontend reads a VM job's pack as it reads a container job's, once, as soon as the
//!   job ended well: there is no wait for a store that has not got it yet, as there is for a Mac
//!   job's. A pack the copy did not give back is absent, and the run is the farm's failure.
//!
//! A VM job's tree is always its tree list, whatever `--executor-input-tree` says: a host
//! directory of manifests is not a tree a guest can read. So, as for a Mac job, a host's refusal of
//! the list sends the next run the list again.

use js_proto::v1::{Mount, MountMode, mount};

use crate::executor::mac::{MAC_OUT_TARGET, TREE_TARGET, mount_at, tree_source};
use crate::executor::out::{PutDirRoots, TASK_IN_TREE};

/// The name of the one object the task writes into its `--out-dir`.
const PACK: &str = "pack";

/// The program a VM job runs: the task tool of the base tree, in the tree at [`TREE_TARGET`].
pub(super) fn vm_command() -> String {
    format!("{TREE_TARGET}{TASK_IN_TREE}")
}

/// The guest paths a VM job's outputs are copied back from: the task's `pack`, below the put
/// mount's target.
pub(super) fn vm_outputs() -> Vec<String> {
    vec![format!("{MAC_OUT_TARGET}/{PACK}")]
}

/// The mounts of a VM job: the tree whose tree list is stored at `tree`, read-only, at
/// [`TREE_TARGET`]; and the put directory `dir` (`cas/b/<run>/<nonce>`) under `roots`' put root,
/// read-write and `no_exec`, at [`MAC_OUT_TARGET`].
pub(super) fn vm_mounts(roots: &PutDirRoots, dir: &str, tree: &str) -> Vec<Mount> {
    let tree = Mount {
        // The guest runs the task tool out of the tree.
        no_exec: false,
        ..mount_at(tree_source(tree), TREE_TARGET, MountMode::ReadOnly)
    };
    let put = mount::Source::HostPath(format!("{}/{dir}", roots.put()));
    vec![tree, mount_at(put, MAC_OUT_TARGET, MountMode::ReadWrite)]
}
