//! The lease an action's platform names (`kbf-lease`), and what a `vm` lease books
//! (`docs/platform-properties.md#kbf-lease`).
//!
//! `kbf-lease` is `action` when absent. `whole_machine` asks for a whole host. `vm` asks for a
//! VM of its own, which needs three more properties: `vm.image`, the guest image as
//! `<name>@sha256:<64 lower-case hex digits>` (the grammar the job service checks,
//! [`VmImage`]), and `kbf-book-cpus` and `kbf-book-mem-gib`, the whole CPUs and GiB the VM books,
//! each a whole number above 0. A `vm` lease without one of them, or with one malformed, is
//! refused naming it. For `action` and `whole_machine` none of the three is read.
//!
//! Every name is read without regard to ASCII case, and a name given twice, also in two
//! spellings, is refused. Values are compared exactly.

use std::num::NonZeroU32;

use js_types::{VmImage, VmImageError};
use kbf_proto::reapi::platform::Property;

/// The reserved platform key that names the lease kind
/// (`docs/platform-properties.md#kbf-lease`).
pub const LEASE_KIND_KEY: &str = "kbf-lease";

/// The lease kinds a request may name. The default is the first.
pub const LEASE_KINDS: [&str; 3] = ["action", "whole_machine", "vm"];

/// The platform key of a `vm` lease's guest image.
pub const VM_IMAGE_KEY: &str = "vm.image";

/// The platform key of the whole CPUs a `vm` lease books.
pub const BOOK_CPUS_KEY: &str = "kbf-book-cpus";

/// The platform key of the whole GiB of memory a `vm` lease books.
pub const BOOK_MEM_GIB_KEY: &str = "kbf-book-mem-gib";

/// Bytes in a GiB.
const GIB: u64 = 1 << 30;

/// The lease an action asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lease {
    /// `kbf-lease=action`, or none: an ordinary job.
    Action,
    /// `kbf-lease=whole_machine`: the job needs a whole host.
    WholeMachine,
    /// `kbf-lease=vm`: the job runs in a VM of its own.
    Vm(VmLease),
}

/// What a `kbf-lease=vm` action books: its guest image and the VM's size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmLease {
    /// The guest image (`vm.image`).
    pub image: VmImage,
    /// The whole CPUs the VM books (`kbf-book-cpus`).
    pub cpus: NonZeroU32,
    /// The whole GiB of memory the VM books (`kbf-book-mem-gib`): the guest's memory and the
    /// VM's own overhead together.
    pub mem_gib: NonZeroU32,
}

impl VmLease {
    /// The CPUs, in thousandths of a core, as the job service books them.
    #[must_use]
    pub fn cpu_millis(&self) -> u64 {
        u64::from(self.cpus.get()) * 1000
    }

    /// The memory, in bytes, as the job service books it.
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        u64::from(self.mem_gib.get()) * GIB
    }
}

/// Why a platform's lease is refused. Each names the property; the client's own value is shown
/// back to it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeaseError {
    /// A property given twice, also in two spellings of its name.
    #[error("platform property {name:?} is given twice (as {first:?} and as {second:?})")]
    Twice {
        /// The property, as kbf spells it.
        name: &'static str,
        /// The first spelling the platform used.
        first: String,
        /// The second spelling.
        second: String,
    },
    /// A `kbf-lease` value kbf does not know.
    #[error("platform property {LEASE_KIND_KEY}={0:?} is not one of {LEASE_KINDS:?}")]
    Unknown(String),
    /// A `vm` lease without one of the properties it needs.
    #[error("{LEASE_KIND_KEY}=vm needs the platform property {name}: {what}")]
    Missing {
        /// The property.
        name: &'static str,
        /// What it gives.
        what: &'static str,
    },
    /// A `vm.image` that is not `<name>@sha256:<64 lower-case hex digits>`.
    #[error("platform property {VM_IMAGE_KEY}={value:?} is not a guest image: {why}")]
    Image {
        /// The value given.
        value: String,
        /// What is wrong with it.
        why: VmImageError,
    },
    /// A size that is not a whole number above 0.
    #[error("platform property {name}={value:?} is not a whole number above 0")]
    Size {
        /// The property.
        name: &'static str,
        /// The value given.
        value: String,
    },
}

impl Lease {
    /// The lease `properties` (the platform's, the Action's or else the Command's) name.
    ///
    /// # Errors
    /// [`LeaseError`]: `kbf-lease` given twice or of a value not in [`LEASE_KINDS`]; and for
    /// `vm`, `vm.image`, `kbf-book-cpus` or `kbf-book-mem-gib` missing, given twice or
    /// malformed.
    pub fn of(properties: &[Property]) -> Result<Self, LeaseError> {
        let Some(kind) = one(properties, LEASE_KIND_KEY)? else {
            return Ok(Self::Action);
        };
        match kind {
            "action" => Ok(Self::Action),
            "whole_machine" => Ok(Self::WholeMachine),
            "vm" => VmLease::of(properties).map(Self::Vm),
            other => Err(LeaseError::Unknown(other.to_owned())),
        }
    }
}

impl VmLease {
    /// The VM `properties` book: its image, then its CPUs, then its memory.
    fn of(properties: &[Property]) -> Result<Self, LeaseError> {
        let image = needed(
            properties,
            VM_IMAGE_KEY,
            "the guest image, <name>@sha256:<64 lower-case hex digits>",
        )?;
        let image = VmImage::parse(image).map_err(|why| LeaseError::Image {
            value: image.to_owned(),
            why,
        })?;
        let cpus = needed(properties, BOOK_CPUS_KEY, "the whole CPUs the VM books")?;
        let cpus = whole(BOOK_CPUS_KEY, cpus)?;
        let mem_gib = needed(
            properties,
            BOOK_MEM_GIB_KEY,
            "the whole GiB of memory the VM books",
        )?;
        let mem_gib = whole(BOOK_MEM_GIB_KEY, mem_gib)?;
        Ok(Self {
            image,
            cpus,
            mem_gib,
        })
    }
}

/// The value of the property `name` (in any case) among `properties`, or `None` when it is
/// absent.
fn one<'p>(properties: &'p [Property], name: &'static str) -> Result<Option<&'p str>, LeaseError> {
    let mut named = properties
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(name));
    let Some(first) = named.next() else {
        return Ok(None);
    };
    match named.next() {
        Some(again) => Err(LeaseError::Twice {
            name,
            first: first.name.clone(),
            second: again.name.clone(),
        }),
        None => Ok(Some(first.value.as_str())),
    }
}

/// The value of the property `name`, which a `vm` lease needs: refused naming `what` it gives
/// when absent.
fn needed<'p>(
    properties: &'p [Property],
    name: &'static str,
    what: &'static str,
) -> Result<&'p str, LeaseError> {
    one(properties, name)?.ok_or(LeaseError::Missing { name, what })
}

/// `value` of the property `name` as a whole number above 0, decimal digits only.
fn whole(name: &'static str, value: &str) -> Result<NonZeroU32, LeaseError> {
    let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    // `str::parse` takes a leading `+` too; the property is digits alone.
    let parsed = match digits {
        true => value.parse::<NonZeroU32>().ok(),
        false => None,
    };
    parsed.ok_or_else(|| LeaseError::Size {
        name,
        value: value.to_owned(),
    })
}

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;
