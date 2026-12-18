//! The class the job service sizes an action's job by, the value of the job's `size-class`
//! label, its history key (below), and the class of its kind, the value of its `size-fallback`
//! label (below). A job that leaves its CPU and memory at zero is booked what the history of its class
//! says (jobscheduler's `docs/design/sizing.md`, section 7.7), so every run of one piece of work
//! must name one class, and no other work may share it.
//!
//! The work is the build target the action belongs to, read from the action's own `buck-out`
//! paths ([`Shape::target`]: buck2 sends no target with the call), what runs on it (the words
//! of its kind, below) and what the action does to it: a test run ([`Shape::test`]) is one
//! mode and anything else, a compile or a link, the other. The class is
//! `<target> <kind words> build` or `<target> <kind words> test`, so one target's actions of
//! different kinds are different classes: a gate or a coverage run that needs a few hundred
//! MiB does not book the memory of its target's largest compile, a compile does not book its
//! test's, and a test not its compile's. An action whose program gives no kind words is
//! `<target> build` or `<target> test`. The words are written as a label value as jobscheduler
//! writes a target's name: `rustc` building `root//crates/kbf-server:kbf-server` is
//! `root.crates.kbf-server.kbf-server.rustc.build`. Every word of the class is free of
//! configuration and content hashes, so one action of one target names one class in every
//! build: buck2's hashes are in the paths, which [`Shape::target`] drops, and the one hash a
//! target's name holds, buildrules' cargo unit hash, is dropped here (`unit_named`, below). A
//! class longer than 63 bytes is cut (see `written`): it keeps its last words, the kind
//! words and the mode, and the hash of the whole name stands for the rest. A test run whose
//! program is the test binary its target built has that binary's `buck-out` pattern as its
//! kind words, which repeat the target, so its class is nearly always cut
//! (`crates.kbf-server.__kbf-server__.test.test-<16 hex>`).
//!
//! **The first directory.** An action whose history key (below) holds its output path, and whose
//! path has a directory under its target's (`cov/` of `cov/tests/test_run_sql_cte/
//! test_run_sql_cte`), has that directory's name after its kind words:
//! `<target> <kind words> <first directory> build`
//! (`komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build`). Its class is then its siblings':
//! the target's actions of its kind that write under the same directory, a Mojo target's coverage
//! compiles of its test binaries (`cov/`), its test binaries' compiles (`tests/`) or its library's
//! (`ungated/`), each group alike in size where the target's compiles together are not. The job
//! service keeps the class's runs, when the job also sends a history key, as the job's target
//! class (jobscheduler's `docs/design/sizing.md`, section 7.8): a new action, whose history key
//! has no run, has its siblings' runs there and the kind's in its fallback class. The service's
//! mean memory charge reads the target class before the kind; its booking reads the kind. An output
//! written directly under the target's directory has no first directory, and an action with no
//! history key of its paths keeps the class without one: its label is then the class the job
//! service keeps its own history under, and keeps that history.
//!
//!
//! **The cargo unit hash.** buildrules names a Rust unit's target after its cargo unit id,
//! `<crate>-<version>:<10 hex>` with `_` for `:`, the hex the hash of the unit's body, and adds
//! the step after it (`_lint`, `_typecheck`, `_flycheck`, `_cov`, and `__bin` for a binary):
//! `kbf//crates/kbf-front:kbf-front-0.1.0_ef71487f6b_lint`. Any change to a unit's sources,
//! features or dependencies changes the hex, so each commit would make every unit above the
//! change a new class and a new key, with a run or two each. The target is read without it
//! (`kbf//crates/kbf-front:kbf-front-0.1.0_lint`), the step kept, so a crate's lint, its
//! binaries, its typecheck and its coverage build stay kinds of their own. A name is read so
//! only when its last `_<10 lowercase hex>` stands after `-` and a version that starts with a
//! digit, and before the end of the name or a step of `_`s and lowercase letters; every other
//! name is kept as it is. The units of one crate and version (its library, each binary, each test
//! target, its build script) differ only in the hex, so they share one class and one key: the
//! history of a crate's compile, not of each of its units.
//!
//! The words are joined as written, so a target whose name ends in what reads as a kind word
//! (`root//a:b.cc` built by a program with no kind words) writes the class of another target's
//! kind (`root//a:b` built by `cc`); the same holds of target names alone (`cell//a:b` and
//! `cell//:a.b`) under jobscheduler's rule, and of a first directory and a kind's second word
//! (`cc` writing under `obj/` and `cc obj` writing a file directly under the target). Such
//! actions share a history.
//!
//! An action whose paths name no target has the class of its shape's key
//! ([`crate::action_usage::ShapeKey`], `shape.<16 hex digits>`): what stays the same across builds of one action, so its runs
//! still share a history, and a class of its own, apart from every other such action.
//!
//! No two sorts of class meet: a target's ends in `.build` or `.test`, or, cut because it is
//! long, in `-` and 16 hex digits; a shape's is `shape.` and 16 hex digits, and is never cut.
//!
//! **The kind** ([`SizeClass::kind`]), sent as the job's `size-fallback` label (jobscheduler's
//! `docs/design/sizing.md`, section 7.8): the class whose history sizes the job while its own
//! class has too few runs. A build farm's cache answers every action whose inputs did not
//! change, so a target gathers runs slowly and, alone, is booked the cold size for its first
//! five; the work of one kind is alike across targets and runs many times a minute, so a kind
//! has an estimate after two of its runs, on any target. The kind is what runs, read from the
//! shape's program words ([`Shape::program`], already free of configuration and content
//! hashes): the first word (the program: a bare name, an absolute path's file name, or the
//! pattern of a tool built under `buck-out`), and the second when it is a word of letters,
//! digits, `-` and `_` only (a subcommand or a flag such as `cc` of `zig cc`, `make` of
//! `env make`, `-c` of `clang -c`; never a word holding a `/`, a `.` or an `@`, a path or a file
//! name with an extension, which would name one target's files. A bare file name such as the
//! `out` of `cc -o out a.c` is kept, and makes a kind of its own), then the test-or-build word of the class: `zig cc build kind` is `zig.cc.build.kind`.
//! A shape's program holds a second word only after a bare-name first one, so a tool built
//! under `buck-out` is its own kind, with every subcommand of it. An action with no program
//! (no arguments) has no kind, and its job names no fallback. The same words, without
//! `kind`, are the kind words of the target's class above. A kind's class ends in `.kind`
//! (or, cut, in `-` and 16 hex digits of a name that ends in `.kind`), so it never meets a
//! target's or a shape's class.
//!
//! **The history key** ([`SizeClass::history_key`]), sent as the job's own field
//! `JobSpec.history_key` (jobscheduler's `docs/design/sizing.md`, section 7.7): the key the job
//! service keeps the action's usage history under, which it takes ahead of the `size-class` label.
//! It names one action of one target: `<target> <action kind> <output path>`, as they are (the
//! target without its cargo unit hash, above), never lowered, cut or hashed, so a booking names the
//! action it belongs to (`komira//src/sdk_exec:sdk_exec mojo_compile
//! cov/tests/test_run_sql_cte/test_run_sql_cte`). The target and the kind alone do not: one
//! program runs every compile of a target (a Mojo library's and each of its test binaries'), and
//! one key for them all books a test binary's compile of tens of GiB from runs of a few hundred
//! MiB. The output path is the action's own: of its output patterns ([`Shape::outputs`], free of
//! configuration and content hashes, in pattern order), the first under its target's directory
//! (`<cell>/<package>/__<name>__/`), the part under that directory, with the target's name in it
//! written without its cargo unit hash as the target is (a buildrules unit's
//! `kbf-front-0.1.0_ef71487f6b/libkbf_front.rlib` is `kbf-front-0.1.0/libkbf_front.rlib`). buck2
//! gives each output to one action, so two actions of one target never share a path, and one
//! action writes the same path in every build, so its runs share one key. A test run has `test`
//! after its kind and before the path: `<target> <kind words> test`, a key of its own; its
//! outputs, under buck2's test execution root, are under no target's directory, so it has no path.
//! An action with no output under its target's directory (its target read from its program), or
//! whose key with the path would be no `js_types::HistoryKey` (1 to 512 bytes of printable ASCII),
//! is `<target> <action kind>` alone.
//!
//! The target and the kind are the client's, and the key `<target_id> <action_mnemonic>`, when
//! its Execute's `RequestMetadata` names both; Buck2 names neither (it sends its build id and its
//! own name and version alone), so for Buck2 they are always the action's own paths'. A client's
//! pair that is no `HistoryKey` leaves the paths' key, and an action with no target, no program,
//! or a target that is not printable ASCII has no key of its own (the job is sent none, and its
//! `size-class` label sizes it). An operation taken up from the state store has no Execute, so
//! its key is always the paths'.
//!
//! The words are written as `js_types::SizeClass::of_target` writes them, byte for byte, by a
//! copy of its rule here (`written`), which the tests hold to jobscheduler's own examples and
//! hashes.

use std::borrow::Cow;

use js_types::HistoryKey;
use kbf_front::ActionLabel;

use crate::action_usage::Shape;

/// The label whose value names a job's class: jobscheduler's `js_types::SIZE_CLASS_LABEL`.
pub(crate) const SIZE_CLASS_LABEL: &str = "size-class";

/// The label whose value names a job's fallback class, its kind: jobscheduler's
/// `js_types::SIZE_FALLBACK_LABEL`.
pub(crate) const SIZE_FALLBACK_LABEL: &str = "size-fallback";

/// Longest label value, in bytes.
const MAX_VALUE_LEN: usize = 63;

/// The bytes a long name keeps: a label value's 63, less `-` and 16 hex digits.
const KEPT_LEN: usize = MAX_VALUE_LEN - 17;

/// The 64-bit FNV-1a offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// The 64-bit FNV-1a prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A job's size class, the class of its kind, and the history key its paths give
/// ([`SizeClass::history_key`]); the class and the kind each a valid value of the labels
/// [`SIZE_CLASS_LABEL`] and [`SIZE_FALLBACK_LABEL`] (1 to 63 bytes of `[a-z0-9._-]`) that starts
/// and ends with a letter or a digit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SizeClass {
    /// The class: the target, the kind's words, the first directory of its output path under the
    /// target when it has one and a history key, and whether it is a test; or the shape's key.
    class: String,
    /// The kind: what runs, and whether it is a test; `None` for an action with no program.
    kind: Option<String>,
    /// The history key the action's own paths give ([`SizeClass::history_key`]): its target's
    /// label (without a cargo unit hash), the kind's words and its output path under the target,
    /// as they are; `None` for an action with no target or no program, or whose key is no
    /// [`HistoryKey`] even without the path.
    history_key: Option<String>,
}

impl SizeClass {
    /// The class of the action whose shape is `shape`, and its kind (see the module docs).
    #[must_use]
    pub fn of_action(shape: &Shape) -> Self {
        let test = if shape.test { "test" } else { "build" };
        let words = kind_words(&shape.program);
        let label = shape.target.as_ref().map(|target| target.label.as_str());
        let target = label.map(unit_named);
        let path = label.and_then(|label| output_under(&shape.outputs, label));
        let history_key = match (&target, &words) {
            (Some(target), Some(words)) => {
                let mode = if shape.test { " test" } else { "" };
                let named = format!("{target} {words}{mode}");
                path.as_ref()
                    .and_then(|path| history_key(&format!("{named} {path}")))
                    .or_else(|| history_key(&named))
            }
            _ => None,
        };
        // The siblings' directory, only for a job its history key names: without a key the
        // class is the job's own, and stays what it was.
        let dir = path
            .as_deref()
            .and_then(first_dir)
            .filter(|_| history_key.is_some());
        let class = match (&target, &words, dir) {
            // Never empty: the test-or-build word is a word.
            (Some(target), Some(words), Some(dir)) => {
                written(&format!("{target} {words} {dir} {test}"))
            }
            (Some(target), Some(words), None) => written(&format!("{target} {words} {test}")),
            (Some(target), None, _) => written(&format!("{target} {test}")),
            (None, _, _) => format!("shape.{}", shape.key),
        };
        Self {
            class,
            kind: words.map(|words| written(&format!("{words} {test} kind"))),
            history_key,
        }
    }

    /// The key the job service keeps the action's usage history under (its `JobSpec.history_key`,
    /// jobscheduler's `docs/design/sizing.md`, section 7.7): `<target_id> <action_mnemonic>` as
    /// the client `sent` them in the Execute's `RequestMetadata` when it sent both and they make a
    /// [`HistoryKey`] (the target without its cargo unit hash), else the key the action's own paths
    /// give, `<target> <kind words> <output path>` (`test` after the kind words for a test run;
    /// no path when it has none, or when the key with it is no [`HistoryKey`]); never lowered, cut
    /// or hashed. `None` when neither makes one (see the module docs).
    pub(crate) fn history_key(&self, sent: &ActionLabel) -> Option<String> {
        let from_client = match (&sent.target, &sent.mnemonic) {
            (Some(target), Some(mnemonic)) => {
                history_key(&format!("{} {mnemonic}", unit_named(target)))
            }
            _ => None,
        };
        from_client.or_else(|| self.history_key.clone())
    }

    /// The class as the label's value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.class
    }

    /// The kind as the value of the label [`SIZE_FALLBACK_LABEL`]; `None` for an action with no
    /// program.
    pub(crate) fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
}

/// `text` when it is a [`HistoryKey`] (1 to 512 bytes of printable ASCII); `None` otherwise, for
/// the key is sent as it is or not at all.
fn history_key(text: &str) -> Option<String> {
    HistoryKey::parse(text)
        .ok()
        .map(|key| key.as_str().to_owned())
}

/// The part under the directory buck2 writes the target `label`'s outputs in
/// (`<cell>/<package>/__<name>__/`, `<cell>/__<name>__/` in the cell's root package) of the first
/// of `outputs` (output patterns, in pattern order) under it, with the target's name in it written
/// without its cargo unit hash as [`unit_named`] writes the name; `None` when none is under it, or
/// the first is the directory itself.
/// `komira/src/sdk_exec/__sdk_exec__/cov/tests/t/t` of `komira//src/sdk_exec:sdk_exec` is
/// `cov/tests/t/t`.
fn output_under(outputs: &[String], label: &str) -> Option<String> {
    // A label read from a path is `<cell>//<package>:<name>`, and no package holds a `:`.
    let (package, name) = label.split_once(':').unwrap_or((label, ""));
    let package = package.replacen("//", "/", 1);
    let dir = format!("{}/__{name}__/", package.trim_end_matches('/'));
    let path = outputs
        .iter()
        .find_map(|output| output.strip_prefix(&dir))
        .filter(|path| !path.is_empty())?;
    Some(path.replace(name, &unit_named(name)))
}

/// The first directory of `path`, an output path under its target's directory: the part before
/// its first `/`, when that part is not empty and something follows the `/`; `None` for a file
/// directly under the target's directory. `cov/tests/t/t` is `cov`; `sdk_exec.mojoc` has none.
fn first_dir(path: &str) -> Option<&str> {
    path.split_once('/')
        .filter(|(dir, rest)| !dir.is_empty() && !rest.is_empty())
        .map(|(dir, _)| dir)
}

/// `label` without buildrules' cargo unit hash (see the module docs): the `_<10 lowercase hex>`
/// of its name (after its last `:`) that stands after `-` and a version (a digit, then digits,
/// letters, `.`, `+` and `-`) and before the end or a step of `_`s and lowercase letters, the
/// last such when there are more; `label` as it is when its name holds none.
/// `kbf//crates/kbf-front:kbf-front-0.1.0_ef71487f6b__bin` is
/// `kbf//crates/kbf-front:kbf-front-0.1.0__bin`.
fn unit_named(label: &str) -> Cow<'_, str> {
    const HEX_LEN: usize = 10;
    let name_at = label.rfind(':').map_or(0, |colon| colon + 1);
    let name = &label[name_at..];
    let is_hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let is_step = |b: u8| b == b'_' || b.is_ascii_lowercase();
    let found = name.match_indices('_').map(|(at, _)| at).rev().find(|&at| {
        let (before, rest) = name.split_at(at);
        // `rest` starts with the `_` found, one byte.
        let Some((hex, step)) = rest[1..].split_at_checked(HEX_LEN) else {
            return false;
        };
        hex.bytes().all(is_hex)
            && (step.is_empty() || step.starts_with('_'))
            && step.bytes().all(is_step)
            && is_versioned(before)
    });
    match found {
        Some(at) => Cow::Owned(format!(
            "{}{}",
            &label[..name_at + at],
            &name[at + 1 + HEX_LEN..]
        )),
        None => Cow::Borrowed(label),
    }
}

/// Whether `text` ends in `-` and a version after something: a digit, then only digits, ASCII
/// letters, `.`, `+` and `-` (`kbf-front-0.1.0`, `serde-1.0.0-rc.1+meta`).
fn is_versioned(text: &str) -> bool {
    let is_version = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-');
    text.match_indices('-').any(|(at, _)| {
        at > 0
            && text.as_bytes().get(at + 1).is_some_and(u8::is_ascii_digit)
            && text[at + 1..].bytes().all(is_version)
    })
}

/// The words that name the kind of an action whose shape's program words are `program` (see
/// the module docs), before the test-or-build word: `None` when the program is no word with a
/// letter or a digit (no arguments, whose program is `-`).
fn kind_words(program: &[String]) -> Option<String> {
    let first = program.first().filter(|first| !written(first).is_empty())?;
    let second = program.get(1).filter(|word| {
        word.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    });
    Some(second.map_or_else(|| first.clone(), |second| format!("{first} {second}")))
}

/// `name` written as a class, as `js_types::SizeClass::of_target` writes a build target's
/// name; empty when the name holds no ASCII letter or digit. Letters are lowered and every run
/// of bytes outside `[a-z0-9_-]` is one `.`, and the result starts and ends with a letter or a
/// digit (`root//crates/js-sched:js-sched` is `root.crates.js-sched.js-sched`). A result
/// longer than 63 bytes keeps its last 46 bytes from the first whole word in them (a word cut
/// in two is dropped, unless the 46 bytes are one word), then `-` and the 16 hex digits of the
/// 64-bit FNV-1a hash of the whole result.
fn written(name: &str) -> String {
    let mut readable = String::with_capacity(name.len());
    for c in name.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-') {
            readable.push(c);
        } else if !readable.ends_with('.') {
            readable.push('.');
        }
    }
    let readable = readable.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if readable.len() <= MAX_VALUE_LEN {
        return readable.to_owned();
    }
    // Every byte is ASCII here, so any index is a char boundary.
    let (dropped, mut kept) = readable.split_at(readable.len() - KEPT_LEN);
    if !dropped.ends_with('.')
        && let Some((_, rest)) = kept.split_once('.')
    {
        kept = rest;
    }
    let kept = kept.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    format!("{kept}-{:016x}", fnv1a(readable.as_bytes()))
}

/// The 64-bit FNV-1a hash of `bytes`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

#[cfg(test)]
#[path = "size_class_tests.rs"]
mod tests;
