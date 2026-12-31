# Platform properties

A build tool describes where an action may run with REAPI platform properties
(`exec_properties` in Bazel and Buck2). kbf reads them from the `Action`'s platform,
or from the `Command`'s when the `Action` carries none. A property may appear once;
a repeated property is refused with `INVALID_ARGUMENT`.

kbf no longer schedules ([direct-js.md](design/direct-js.md)): every Execute that misses the
action cache is one job of the job service, which decides where and when it runs. These properties
are the ones kbf reads when it makes that job:

| Property | Values | Default | Effect |
|---|---|---|---|
| `kbf-lease` | `action`, `whole_machine`, `vm` | `action` | `whole_machine` makes the job ask for a whole host, with nothing beside it; `vm` makes it run in a VM of its own (see [`kbf-lease`](#kbf-lease)). |
| `vm.image` | a guest image, `<name>@sha256:<64 lower-case hex digits>` | none | The guest image a `kbf-lease=vm` action's VM boots; required with `vm`, not read otherwise (see [`kbf-lease=vm`](#kbf-leasevm)). |
| `kbf-book-cpus`, `kbf-book-mem-gib` | a whole number above 0 | none | The whole CPUs and GiB of memory a `kbf-lease=vm` action's VM books; required with `vm`, not read otherwise. |
| `OSFamily`, `os` | `linux`; `darwin`, `macos`, `macosx`, `osx` (any case) | `linux` | A macOS value makes the job a Mac job (see [macOS](#macos)). |
| `ISA`, `Arch`, `arch` | `x86-64`, `x86_64`, `amd64`; `arm-a64`, `arm64`, `aarch64`; an ISA level such as `x86-64-v3` or `armv8.2-a` (any case) | any | The architecture of the host the action needs. A Linux action runs on `--executor-arch` hosts, and one that names arm64 on arm64 hosts when the frontend is given `--executor-arm64-base-image`; a Mac action on arm64 Macs. An action that names an architecture the executor's hosts are not is refused with `INVALID_ARGUMENT`, no capable worker, and is not run. The ISA level beyond the architecture is not read (see [Where an action runs](#where-an-action-runs)). |
| `os_version` | a version such as `26` or `26.1` | any | The least macOS a Mac action takes; read only for a Mac action (a value that is no version is refused for any action). |
| `xcode` | any | none | Not read and not sent: part of the action digest only, so actions that differ by it are cached apart (see [macOS](#macos)). |
| `container-image` | the executor's base image, by digest; for an arm64 Linux action of a frontend given `--executor-arm64-base-image`, that image | the base image of the action's architecture | The base environment the Command sees. |
| `kbf-network` | `allow`, `loopback` | absent: no network | `allow` lets the action's Command use the network; `loopback` keeps it to loopback and Unix sockets, and asks a Mac job for Unix sockets (see [`kbf-network`](#kbf-network)). |
| `kbf-mount` | `local` | absent: no mount | Lets a Mac action mount a file system below its job's directory (see [macOS](#macos)); not read for a Linux action. |
| `fuse-device` | `true` | absent: no device | Gives a Linux action's job `/dev/fuse`, with no capability (see [`fuse-device`](#fuse-device)). Any other value, and a Mac or `kbf-lease=vm` action that names it, is refused with `INVALID_ARGUMENT`. |

Any other value of `kbf-lease` is refused with `INVALID_ARGUMENT`. `kbf-book-cpus` and
`kbf-book-mem-gib` are read only for a `kbf-lease=vm` action, whose VM they size. Every other
property (`gpu`, `Pool`, ...) is accepted and does nothing: kbf does not match an
action to a worker by it and books no cores, GPUs or memory for it (any job but a VM's asks for no CPU
and no memory; the job service sizes it from the
history of the action (its build target, its kind and its output path under the target), which kbf gives it as the job's `history_key` (its build target, kind and the output path's first directory are its `size-class` label), and of
its kind, the job's `size-fallback` label). Like
every platform property they are part of the action digest, so changing one reruns the action
once.

### Property names are read in any case

kbf reads every property name it knows without regard to ASCII case, so a property
meant for kbf is never ignored because of how it is spelled: `osfamily=darwin`,
`OSFAMILY=Darwin` and `OSFamily=darwin` all ask for a Mac. This holds for `OSFamily` and
for the kbf keys (`OS` is `os`, and the reserved `kbf-lease`). Values are compared as described
for each key: `OSFamily` values in any case, kbf's own keys' values exactly.

One property sent under two spellings of its name (`gpu` and `GPU`, `OSFamily` and
`osfamily`) is refused with `INVALID_ARGUMENT`, as is one requirement named twice
through two names (`OSFamily` and `os`, `ISA` and `arch`). A name kbf does not know,
in any case, is not acted on.

`container-image` is read by the executor (`--executor js-agent`), and only in exactly that
spelling. It names the base environment the Command sees; an action that names an image other
than the executor's base image is refused as invalid, and one that names none gets the base
([kbf-modes.md](deploy/kbf-modes.md)). `Container-Image` is a name kbf does not know, so the
action runs as if it named no image.

## Where an action runs

kbf does not place an action. The job it makes asks for a Linux host of the executor's
architecture (`--executor-arch`) in a container, or, for an action that names a Mac, an arm64 Mac
of the job service's. An action whose `ISA`, `Arch` or `arch` names another architecture is
refused with `INVALID_ARGUMENT` (`no capable worker: the action's platform asks for an arm64 host,
and this executor runs its Linux actions on x86_64 hosts only (--executor-arch)`) before anything
of it runs, so its result is never made on, and cached from, a host of another architecture.

A frontend of x86_64 hosts given `--executor-arm64-base-image` serves the Linux actions that name
arm64 too, so one engine address takes a build that mixes x86_64 and arm64 actions. Such an
action is a job that asks for an arm64 Linux host (`arch=arm64`) in a container, its tree written
over the release's arm64 base tree, and its `container-image` may name the arm64 base image and
no other (the x86_64 base image is refused, naming the flag). An action that names x86_64, or no
architecture, is the same job as on a frontend without the flag. On a farm with no arm64 host
(no pool of `arch=arm64`), the job service refuses the job when it is submitted, and the action
fails at once with `INVALID_ARGUMENT` (`the job service refused the job: no-capable-host`); it
never waits for a host. The architecture is part of the action's platform, and so of the action's
digest, the key its result is cached under: the same command named for x86_64 and for arm64 is
two actions, and the result of one is never the other's.

A
result a release before v0.0.184 cached that way is still served until its row is dropped
([kbf-modes.md](deploy/kbf-modes.md#results-of-another-architecture-from-before-the-refusal)). Only
the architecture is held: an ISA level (`x86-64-v3`) is read as its architecture, and the host's
level is not compared. Buck2 and Bazel name the platform with `OSFamily`:

```starlark
# Buck2: an execution platform's executor config
remote_execution_properties = {"OSFamily": "linux"}
```

```starlark
# Bazel: a platform for actions that must run on the Macs
platform(
    name = "macos_arm64",
    exec_properties = {"OSFamily": "Darwin"},
)
```

An action that asks for something the executor cannot run (a Mac when no Macs are configured, a
whole machine or a VM on a Mac, a `container-image` other than the base) is refused at once as the
caller's, `INVALID_ARGUMENT`. kbf never waits for a worker that satisfies a platform: an action
the job service cannot place is the job service's to hold, and kbf reads its job back until it
ends.

## `kbf-lease`

`kbf-lease=action` (the default) is an ordinary job. `kbf-lease=whole_machine` makes the job
need a whole host of the executor's architecture and nothing beside it, for the action's timeout
and the run margin. It cannot be a put-directory job (`--task-out-mode put-dir`), and a Mac
action cannot ask for it: both are refused as the caller's. For a share or a whole host this is
the only property kbf reads to size the job: `gpu`, `kbf-book-cpus` and `kbf-book-mem-gib` are
not read for them.

### `kbf-lease=vm`

`kbf-lease=vm` makes the job run in a VM of its own, which the job service boots for it from a
guest image and destroys when it ends (jobscheduler's `docs/design/vm-leases-linux.md`). The
action names three more properties, each required:

- `vm.image`: the guest image, `<name>@sha256:<64 lower-case hex digits>`, the digest of the
  image's manifest. The job is placed only on a host that holds an image of that digest.
- `kbf-book-cpus`: the whole CPUs the VM books, a whole number above 0.
- `kbf-book-mem-gib`: the whole GiB the VM books, a whole number above 0: the guest's memory and
  the VM's own overhead together.

One that is missing, malformed or given twice (in any two spellings of its name) is refused with
`INVALID_ARGUMENT` at the Execute, naming it, before any input is read. The job is a
put-directory job with `runtime` vm, the guest image as its `vm.image`, and the booked CPUs and
memory as its needs; it has no size class and no history key, since the VM is booked in full. A
Mac action cannot ask for a VM: it is refused as the caller's. For `action` and `whole_machine`
none of the three is read.

The job makes the request a Mac job makes for its inputs: it has no layer and no image (the
guest image is the whole root), and two mounts under the guest's `/work`, the action tree
read-only at `/work/.kbf-tree` from tierstore's mount provider (always its tree list, whatever
`--executor-input-tree` says), and the run's put directory read-write at `/work/.kbf-out`. The
guest runs `kbf-task` from the tree, which copies the inputs out of the tree into
`/work/kbf-work` and writes the action's one object to `/work/.kbf-out/pack`; the job names that
file as its one output (`vm.outputs`). The job service copies it into the put directory before it
answers the job's end, and kbf reads it from there as it reads a container job's. A job that ended
well with no pack there is the farm's failure, and the action runs again.

The job service takes these mounts on a VM job (jobscheduler's `docs/design/vm-leases-linux.md`,
section 9.2: at most eight read-only mounts, one read-write mount, no copy-on-write mount, and no
target at or below `/inputs` or `/outputs`), and places a VM job with mounts only on a host that
reports `vm-mounts=true`. With no such host, and no provider that could launch one, it refuses
the job `no-capable-host`, and the action fails with `INVALID_ARGUMENT` ("the job service
refused the job: no-capable-host"), as for every job no host could run.

A job that ends because it passed its memory limit is run again by the job service itself, with a
larger booking; once the job service gives up, kbf answers `FAILED_PRECONDITION` (out of memory,
reason `ACTION_OUT_OF_MEMORY`) at once, without submitting it again. A job whose host ran out of
memory is placed again by the job service too, and once it gives up kbf answers `UNAVAILABLE`
naming the host, at once. kbf keeps no ladder of sizes and remembers no size for the action.

## `fuse-device`

`fuse-device=true` is what buildrules' `blackbox_test(devices = ["fuse"])` sends, for a test that
mounts a FUSE file system. The job of such an action asks the job service for the FUSE device
alone (`Constraints.fuse_device`; jobscheduler's `docs/design/agent-privilege.md`, section 8):
`/dev/fuse` in its container and its device rule, with no capability and a plain job's seccomp
filter. The job mounts FUSE as its own user, from a user and mount namespace it makes itself. The
job service places it only on a host whose agent reports `fuse-device=true` (started with
`--allow-fuse-device`); until such a host can take it, the job waits in the job service's queue,
as any job it cannot place yet. Nothing else of the job changes: its network
is still none.

The name is read in any case, the value exactly: `fuse-device=false`, `=1` or `=TRUE` is refused
with `INVALID_ARGUMENT`, naming it, as is the property given twice or empty. Only a contained
Linux job can have the device: a Mac action, whose job runs natively (the job service refuses the
device for it), and a `kbf-lease=vm` action, whose guest is not given the host's device, that ask
for it are refused with `INVALID_ARGUMENT` before anything of them runs. `fuse-jobs`, the job service's key of the device
with `CAP_SYS_ADMIN`, is not read: kbf gives no job a capability.

## macOS

An action whose platform names `OSFamily` (or `os`) `macos`, `darwin`, `macosx` or `osx` runs as a
js-agent job on a Mac of the job service ([actions-as-jobs.md](design/actions-as-jobs.md)
section 14), when the executor is given the release's macOS `kbf-task` bundle
(`--executor-mac-task-bundle`); without it the action is refused. `os_version=26` means macOS 26
or newer, held against `--executor-mac-os-version`. kbf reads no `vm.image` (a Mac action cannot ask for `kbf-lease=vm`), `ios.device` or
simulator property: they are accepted and do nothing.

A Mac job asks the job service for `os=macos` and `arch=arm64` and nothing else: no Xcode, no
runtime and no least version (the executor holds `os_version` itself). Beside those it asks only
for the native options its action names ([below](#unix-sockets-and-mounts-on-a-mac)). It runs on any Mac of the
job service, whose agent runs it natively as the job's own slot user under a Seatbelt profile. The
Macs have only the Command Line Tools, so an action that needs Xcode itself does not run there.

`xcode` is not read and not sent: an action may name it or not, with any value, and its job is the
same. Like every property it is part of the action digest, so the same action naming two builds
is two cache entries. Like every capability key it is read with the platform, though: an empty
`xcode` or one given twice (in any two spellings) is refused as malformed, for any action. So is
an `os_version` that is no version, for any action (the job service's reader parses it as a
least version); a Mac action's must also be `<major>[.<minor>[.<patch>]]` of digits.

```starlark
# Bazel: a platform for actions that run on the Macs
platform(
    name = "macos_arm64",
    exec_properties = {"OSFamily": "Darwin"},
)
```

### Unix sockets and mounts on a Mac

A Mac job runs under the agent's sandbox, which gives it TCP and UDP on the Mac's loopback and
nothing else of the network, no Unix socket and no mount. Two properties of a Mac action ask the
job service for more, each sent as one of the job's native options:

| Property | The job may also |
|---|---|
| `kbf-network=loopback` | bind and connect Unix sockets below its own run directory (the job service's `unix_sockets`) |
| `kbf-mount=local` | mount a file system at a directory below its own run directory, as the job's own user: an NFS export served on the Mac's loopback, or a disk image (the job service's `local_mounts`); everything mounted there is unmounted when the job ends |

Without them a Mac job is sent as before, with no native options. The job service places a job
that asks for either only on a Mac whose agent reports it can give it. A job service released
before these options skips them and runs the job without either; kbf does not check its answer
for them, so on such a service the action's first Unix socket or mount fails in the job. The Macs'
`kbf-task` bundle (`--executor-mac-task-bundle`) is configured apart from the frontend, and must
be of kbf v0.0.167 or later: an earlier `kbf-task` takes no `kbf-network` value but `allow`, so it
refuses `loopback` before the Command starts (exit 11, run-start). The frontend then reports
`Unavailable: the task tool exited nonzero (exit code Some(11))`, and the action runs again until
its tries are spent. `kbf-network=allow` asks
a Mac job for neither and does not lift the agent's sandbox: on a Mac the job, not `kbf-task`,
is the sandbox. Any other value of either property (`Loopback`, `nfs`, an empty one), and either
given twice in any spellings of its name, is refused with `INVALID_ARGUMENT` naming it. The names
are read in any case, the values exactly. A Linux action's `kbf-mount` is not read, and its
`kbf-network` is read by `kbf-task` ([`kbf-network`](#kbf-network)).

```starlark
# Bazel: a Mac test that starts a server on loopback and Unix sockets, and mounts its NFS export
platform(
    name = "macos_arm64_loopback_nfs",
    exec_properties = {
        "OSFamily": "Darwin",
        "kbf-network": "loopback",
        "kbf-mount": "local",
    },
)
```

## `kbf-network`

The Command of an action runs without the network: `kbf-task`, the tool that runs it inside
the job, installs a seccomp filter in the Command's process before it executes, and every
process the Command starts inherits it. The filter refuses, with `EPERM`, `socket` and
`socketpair` for every domain but `AF_UNIX` (so `AF_INET`, `AF_INET6`, `AF_NETLINK`,
`AF_PACKET`, `AF_VSOCK` and the rest), and `io_uring_setup`, `io_uring_enter` and
`io_uring_register` (a ring can make a socket without calling `socket`). A call under another
system call ABI is killed with `SIGSYS` (exit code 159). It needs no capability, and it sets
`no_new_privs`, so a setuid program the Command starts gains nothing. Only `kbf-task`'s own
fetch of the inputs and upload of the pack use the network.

`kbf-network=allow` turns that off for one action, for a test that needs a real socket or a
step that fetches from the internet; `kbf-task` writes one line naming the action digest and
the property to its standard error. `kbf-network=loopback` names what a Command gets without
the property, loopback and Unix sockets, so `kbf-task` runs it as if the property were absent;
on a Mac it also asks the job for Unix sockets ([macOS](#unix-sockets-and-mounts-on-a-mac)). Any
other value (`Allow`, `true`, an empty one) or the property given twice is refused: the action
fails without running and `kbf-task` exits 11 (run-start). The name is read in any case. Like every platform property it is part of the
action digest, so the same action with and without it are two cache entries.

Two layers keep the Command off the network. First, the Command gets a user and network
namespace of its own, with its own user and group id inside (`unshare` of
`CLONE_NEWUSER|CLONE_NEWNET`, a map of its own ids to themselves, `lo` raised): it sees one
interface, `lo`, and has no route anywhere else. Then the seccomp filter goes in. Which filter
depends on whether every namespace step succeeded:

| every namespace step succeeded | the filter lets the Command make |
|---|---|
| yes | `AF_UNIX`, `AF_INET` and `AF_INET6` sockets: `127.0.0.1` works (a test can start a server and connect to it); a connect to any other address fails with `ENETUNREACH`. `AF_NETLINK`, `AF_PACKET`, every other domain and io_uring are refused |
| no | `AF_UNIX` sockets only: every `AF_INET` and `AF_INET6` socket is refused with `EPERM`, as are all the others above |

The namespace needs the host to let an unprivileged user namespace keep its capabilities.
Where an AppArmor setting restricts that (Ubuntu's `apparmor_restrict_unprivileged_userns`,
which a container profile that allows `userns` lifts) a step fails with `EPERM`; the run goes
on under the strict filter, and a Command whose maps could not be written sees itself as the
overflow user (65534). `kbf-task` writes one line per action to standard error saying which
mode it ran in:

```
kbf-task: action <digest>: network: netns (loopback only) + seccomp
kbf-task: action <digest>: network: seccomp only, no inet (netns: <step> <errno>)
kbf-task: action <digest>: platform property kbf-network=allow: the Command runs with the network
```

where the step is `unshare`, `setgroups`, `uid_map`, `gid_map` or `loopback`. The same `unshare`
also makes the Command's mount and PID namespaces, whatever this property says, and a second line
says how they came out: `kbf-task: action <digest>: sandbox: mount and pid namespaces`, or
`sandbox: incomplete (<step> <errno>)` (what the Command sees in them is in
[kbf-modes.md](deploy/kbf-modes.md), "What an action's Command sees in its job"). A Command that
runs as root (uid 0) gets no user or network namespace, because a user namespace that maps only its own id would
make `chown` to another user, `setuid` and `setgroups` fail for it (`tar`, `dpkg`, `apt`); it
runs under the strict filter, and the line says `network: seccomp only, no inet (netns:
skipped for uid 0)`.
`kbf-task` also makes itself non-dumpable (`PR_SET_DUMPABLE` 0) before it opens a socket, so
the Command, which runs as the same user, cannot `ptrace` it, take its sockets with
`pidfd_getfd` or read its memory through `/proc`.
On macOS `kbf-task` has no seccomp filter or namespace. It runs the Command alone under
`/usr/bin/sandbox-exec`, with the profile of `crates/kbf-seatbelt`: everything is allowed except handing work to `launchd` and writing a
preference, a Command denied the network gets a denial of every network operation but loopback and Unix sockets, and for every Command reading the files this tool holds a
credential or presigned URL in is denied, as are writing it and renaming or removing the
directories above it (`--grant-token-file`, `--pack-url-file`, `--put-urls-file`). A Command with `kbf-network=allow` gets the profile without the network
clause. The line for a denied Command is `kbf-task: action <digest>: network: sandbox-exec profile
(no network but loopback and unix sockets)`. The limits are the profile's: any Unix socket stays
open, so DNS lookups still go out through the system's resolver, and a connect to the node's own
non-loopback address was allowed under the denial on the macOS runner. The profile does not limit
other writes, helper daemons reached by `mach-lookup` and other services on the node stay reachable, and a credential given as a flag value (`--insecure-argv-secrets`) stays in this tool's
argv. The macOS `kbf-task` is released only as the bundle a Mac job runs
([artifacts.md](artifacts.md#the-macos-kbf-task-bundle)), and runs the Command directly there: the
agent's sandbox is its sandbox, and this profile is not applied. On a system that is neither Linux nor macOS there is
no confine, and a Command denied the network is refused there (exit 15).
