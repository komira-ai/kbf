use std::num::NonZeroU32;

use kbf_proto::reapi::platform::Property;

use super::{BOOK_CPUS_KEY, BOOK_MEM_GIB_KEY, Lease, LeaseError, VmLease};

const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn props(pairs: &[(&str, &str)]) -> Vec<Property> {
    pairs
        .iter()
        .map(|(name, value)| Property {
            name: (*name).to_owned(),
            value: (*value).to_owned(),
        })
        .collect()
}

fn image() -> String {
    format!("blackbox@sha256:{HEX}")
}

/// A `vm` lease's platform with `image`, 4 CPUs and 8 GiB, and `more` after them.
fn vm_with(image: &str, more: &[(&str, &str)]) -> Vec<Property> {
    let mut all = vec![
        ("kbf-lease", "vm"),
        ("vm.image", image),
        ("kbf-book-cpus", "4"),
        ("kbf-book-mem-gib", "8"),
    ];
    all.extend_from_slice(more);
    props(&all)
}

fn whole(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("above 0")
}

/// Asserts that a `vm` lease gives its image and its size, and the size as the job service
/// books it: 4 CPUs are 4000 thousandths, 8 GiB are 8 * 2^30 bytes, and the largest sizes do
/// not overflow. Catches a lease that drops the image or swaps the two sizes, and CPUs or GiB
/// converted with the wrong unit.
#[test]
fn a_vm_lease_gives_its_image_and_its_size() {
    let lease = Lease::of(&vm_with(&image(), &[])).expect("a vm lease");
    let Lease::Vm(vm) = lease else {
        panic!("not a vm lease: {lease:?}");
    };
    assert_eq!(vm.image.as_str(), image());
    assert_eq!((vm.cpus, vm.mem_gib), (whole(4), whole(8)));
    assert_eq!(vm.cpu_millis(), 4000);
    assert_eq!(vm.memory_bytes(), 8 << 30);

    let largest = VmLease {
        cpus: NonZeroU32::MAX,
        mem_gib: NonZeroU32::MAX,
        ..vm
    };
    assert_eq!(largest.cpu_millis(), u64::from(u32::MAX) * 1000);
    assert_eq!(largest.memory_bytes(), u64::from(u32::MAX) << 30);
}

/// Asserts that every name of a `vm` lease is read in any case. Catches a `VM.Image` or a
/// `KBF-BOOK-CPUS` ignored and the lease refused as if it named none.
#[test]
fn a_vm_lease_reads_its_names_in_any_case() {
    let platform = props(&[
        ("KBF-Lease", "vm"),
        ("VM.Image", &image()),
        ("Kbf-Book-Cpus", "1"),
        ("KBF-BOOK-MEM-GIB", "2"),
    ]);
    let Ok(Lease::Vm(vm)) = Lease::of(&platform) else {
        panic!("not a vm lease");
    };
    assert_eq!((vm.cpus, vm.mem_gib), (whole(1), whole(2)));
}

/// Asserts that `action`, `whole_machine` and no `kbf-lease` are as before: none of the VM's
/// properties is read for them, so a malformed `vm.image` or size beside them is not refused.
/// Catches the VM's rules applied to every action.
#[test]
fn action_and_whole_machine_read_no_vm_property() {
    let beside = [
        ("vm.image", "not-an-image"),
        ("kbf-book-cpus", "0"),
        ("kbf-book-mem-gib", "lots"),
    ];
    for (kind, lease) in [
        (None, Lease::Action),
        (Some("action"), Lease::Action),
        (Some("whole_machine"), Lease::WholeMachine),
    ] {
        let mut platform: Vec<(&str, &str)> = kind.map(|k| ("kbf-lease", k)).into_iter().collect();
        platform.extend_from_slice(&beside);
        assert_eq!(Lease::of(&props(&platform)), Ok(lease), "{kind:?}");
    }
    assert_eq!(Lease::of(&[]), Ok(Lease::Action));
}

/// Asserts the refusal of a `vm` lease that lacks a property it needs, naming that property and
/// what it gives, by exact message, in the order image, CPUs, memory. Catches a VM booked with
/// no image or no size, which the job service would size from a class's history or refuse.
#[test]
fn a_vm_lease_without_a_property_it_needs_is_refused_naming_it() {
    let missing =
        |pairs: &[(&str, &str)]| Lease::of(&props(pairs)).expect_err("refused").to_string();
    let image = image();
    assert_eq!(
        missing(&[
            ("kbf-lease", "vm"),
            ("kbf-book-cpus", "4"),
            ("kbf-book-mem-gib", "8"),
        ]),
        "kbf-lease=vm needs the platform property vm.image: the guest image, \
         <name>@sha256:<64 lower-case hex digits>"
    );
    assert_eq!(
        missing(&[
            ("kbf-lease", "vm"),
            ("vm.image", &image),
            ("kbf-book-mem-gib", "8"),
        ]),
        "kbf-lease=vm needs the platform property kbf-book-cpus: the whole CPUs the VM books"
    );
    assert_eq!(
        missing(&[
            ("kbf-lease", "vm"),
            ("vm.image", &image),
            ("kbf-book-cpus", "4")
        ]),
        "kbf-lease=vm needs the platform property kbf-book-mem-gib: the whole GiB of memory the \
         VM books"
    );
    assert_eq!(
        missing(&[("kbf-lease", "vm")]),
        "kbf-lease=vm needs the platform property vm.image: the guest image, \
         <name>@sha256:<64 lower-case hex digits>",
        "the image is named first"
    );
}

/// Asserts that a `vm.image` that is not `<name>@sha256:<64 lower-case hex digits>` is refused,
/// naming the property, the value and what is wrong, by exact message: no digest (a tag, or a
/// bare name), a digest of upper-case hex, of 63 or 65 digits, or of another algorithm, an
/// empty value, and a name that is empty, upper-case, starts with a dot, or is 57 bytes long.
/// The longest name, 56 bytes, is taken. Catches a reference the job service would refuse
/// accepted here, so the action would be submitted and fail there.
#[test]
fn a_malformed_guest_image_is_refused_naming_what_is_wrong() {
    let no_digest = "a guest image needs a digest: <name>@sha256:<64 lower-case hex digits>";
    let bad_digest = "the digest of a guest image must be 64 lower-case hex digits";
    let bad_name = "the name of a guest image must be 1 to 56 bytes of a-z, 0-9, dot, underscore \
                    and dash, starting with a letter or digit";
    let upper = HEX.to_uppercase();
    let cases = [
        ("blackbox:latest".to_owned(), no_digest),
        ("blackbox".to_owned(), no_digest),
        (String::new(), no_digest),
        (format!("blackbox@sha512:{HEX}"), no_digest),
        (format!("blackbox@sha256:{upper}"), bad_digest),
        (format!("blackbox@sha256:{}", &HEX[1..]), bad_digest),
        (format!("blackbox@sha256:{HEX}0"), bad_digest),
        (format!("@sha256:{HEX}"), bad_name),
        (format!("BlackBox@sha256:{HEX}"), bad_name),
        (format!(".blackbox@sha256:{HEX}"), bad_name),
        (format!("{}@sha256:{HEX}", "a".repeat(57)), bad_name),
    ];
    for (value, why) in cases {
        let refused = Lease::of(&vm_with(&value, &[])).expect_err(&value);
        assert_eq!(
            refused.to_string(),
            format!("platform property vm.image={value:?} is not a guest image: {why}"),
        );
    }
    let longest = format!("{}@sha256:{HEX}", "a".repeat(56));
    assert!(matches!(
        Lease::of(&vm_with(&longest, &[])),
        Ok(Lease::Vm(_))
    ));
}

/// Asserts that a size that is not a whole number above 0 is refused, naming the property and
/// the value, by exact message: 0, a negative, a fraction, a leading `+`, a space, an empty
/// value, a word, and a number past `u32`. 1 and `u32::MAX` are taken, and leading zeros are
/// digits. Catches a VM of no CPU or no memory, or a size read loosely.
#[test]
fn a_size_that_is_not_a_whole_number_above_zero_is_refused() {
    let image = image();
    for (name, other) in [
        (BOOK_CPUS_KEY, BOOK_MEM_GIB_KEY),
        (BOOK_MEM_GIB_KEY, BOOK_CPUS_KEY),
    ] {
        let with = |value: &str| {
            Lease::of(&props(&[
                ("kbf-lease", "vm"),
                ("vm.image", &image),
                (other, "2"),
                (name, value),
            ]))
        };
        for value in ["0", "-1", "1.5", "+4", " 4", "", "four", "4294967296"] {
            let refused = with(value).expect_err(value);
            assert_eq!(
                refused,
                LeaseError::Size {
                    name,
                    value: value.to_owned(),
                },
            );
            assert_eq!(
                refused.to_string(),
                format!("platform property {name}={value:?} is not a whole number above 0"),
            );
        }
        for value in ["1", "4294967295", "007"] {
            assert!(matches!(with(value), Ok(Lease::Vm(_))), "{name}={value}");
        }
    }
}

/// Asserts that each property of a `vm` lease given twice, also in two spellings, is refused
/// naming both spellings, by exact message; and `kbf-lease` too. Catches two values resolved
/// silently by order, so the VM booked is not the one the client meant.
#[test]
fn a_property_given_twice_is_refused_naming_both_spellings() {
    let image = image();
    for (name, again, value) in [
        ("vm.image", "VM.IMAGE", image.as_str()),
        ("kbf-book-cpus", "Kbf-Book-Cpus", "4"),
        ("kbf-book-mem-gib", "kbf-book-mem-gib", "8"),
    ] {
        let refused = Lease::of(&vm_with(&image, &[(again, value)])).expect_err(name);
        assert_eq!(
            refused.to_string(),
            format!("platform property {name:?} is given twice (as {name:?} and as {again:?})"),
        );
    }
    let refused = Lease::of(&props(&[("kbf-lease", "vm"), ("KBF-LEASE", "action")]))
        .expect_err("kbf-lease twice");
    assert_eq!(
        refused.to_string(),
        "platform property \"kbf-lease\" is given twice (as \"kbf-lease\" and as \"KBF-LEASE\")"
    );
}

/// Asserts that a `kbf-lease` value kbf does not know is refused by exact message, listing the
/// three it knows; values are compared exactly, so `VM` is not `vm`. Catches an unknown lease
/// run as an ordinary action.
#[test]
fn an_unknown_lease_is_refused_listing_the_known_ones() {
    let image = image();
    for value in ["VM", "pool", ""] {
        let platform = props(&[
            ("kbf-lease", value),
            ("vm.image", &image),
            ("kbf-book-cpus", "4"),
            ("kbf-book-mem-gib", "8"),
        ]);
        let refused = Lease::of(&platform).expect_err(value);
        assert_eq!(
            refused.to_string(),
            format!(
                "platform property kbf-lease={value:?} is not one of [\"action\", \
                 \"whole_machine\", \"vm\"]"
            ),
        );
    }
}
