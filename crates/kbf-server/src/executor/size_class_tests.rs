use kbf_front::ActionLabel;

use super::{SizeClass, first_dir, fnv1a, unit_named, written};
use crate::action_usage::Shape;

/// A configuration hash buck2 puts after the cell.
const CFG: &str = "7a3c1e9f0b2d4c68";

fn shape(argv: &[&str], outputs: &[&str]) -> Shape {
    let owned = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    Shape::of(&owned(argv), &owned(outputs))
}

/// Whether `class` is a value jobscheduler's `size-class` label takes, as `js_types::Labels`
/// checks one (1 to 63 bytes of `[a-z0-9._-]`), starting and ending with a letter or a digit.
fn is_label_value(class: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    (1..=63).contains(&class.len())
        && class
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        && edge(class.chars().next())
        && edge(class.chars().last())
}

/// Asserts that a name is written exactly as `js_types::SizeClass::of_target` (jobscheduler
/// 1cb35cd9) writes it, for its own examples and for long names, cut and hashed; the expected
/// values are that function's output. Catches a copy that drifts from jobscheduler's rule: a
/// separator kept, doubled or dropped, a letter left upper, a cut at another byte or inside a
/// word, another hash, or a hash of the kept part only. Any of these would name another class
/// than the one jobscheduler documents for the target, and split a target's history.
#[test]
fn a_name_is_written_as_jobscheduler_writes_a_target() {
    let deep = format!("root//{}:integration_test", "deep/".repeat(20));
    let cases = [
        (
            "root//crates/js-sched:js-sched".to_owned(),
            "root.crates.js-sched.js-sched",
        ),
        (
            "root//crates/kbf-server:kbf-server build".to_owned(),
            "root.crates.kbf-server.kbf-server.build",
        ),
        ("cell//:name build".to_owned(), "cell.name.build"),
        (
            "root//Foo/Bar:My_Test test".to_owned(),
            "root.foo.bar.my_test.test",
        ),
        (
            "root//a:b (prelude//platforms:default#0123)".to_owned(),
            "root.a.b.prelude.platforms.default.0123",
        ),
        ("//pkg:été".to_owned(), "pkg.t"),
        ("-_//:a_-".to_owned(), "a"),
        (
            format!("a{}", "b".repeat(63)),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-16a1d065369639a6",
        ),
        (
            deep.clone(),
            "deep.deep.deep.deep.deep.deep.integration_test-04ad921dee837d4a",
        ),
        (
            format!("{deep} build"),
            "deep.deep.deep.deep.integration_test.build-5114dc965f8e796c",
        ),
        (
            format!(
                "root//komira/crates/{}:a_test_target_with_a_long_name build",
                "very_long_package_name/".repeat(3)
            ),
            "a_test_target_with_a_long_name.build-c2c6065f601fc264",
        ),
        (
            format!("{}:{}", "a".repeat(30), "b".repeat(45)),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-3aa06ef8153bf7ef",
        ),
        (
            format!("{}:{}", "a".repeat(29), "b".repeat(46)),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-7cf8eb79e63c1476",
        ),
        (
            format!("{}:{}:{}", "a".repeat(29), "b".repeat(20), "c".repeat(25)),
            "bbbbbbbbbbbbbbbbbbbb.ccccccccccccccccccccccccc-74f3889cefbb57dd",
        ),
        (
            format!("{}-{}", "a".repeat(40), "b".repeat(45)),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-e4aaa2549354cafe",
        ),
    ];
    for (name, class) in cases {
        assert_eq!(written(&name), class, "{name:?}");
        assert!(is_label_value(class), "{class:?}");
    }
}

/// Asserts that a name of 63 bytes is kept whole and one of 64 is cut to exactly 63, and that a
/// name with no ASCII letter or digit is written empty (jobscheduler's `None`). Catches an
/// off-by-one at the label's length limit, and a separator-only name written as a class.
#[test]
fn the_label_length_is_the_limit_and_a_bare_name_is_empty() {
    let fits = format!("a{}", "b".repeat(62));
    assert_eq!(written(&fits), fits);
    assert_eq!(written(&format!("a{}", "b".repeat(63))).len(), 63);
    for bare in ["", "//:", "-_-", "...", "日本"] {
        assert_eq!(written(bare), "", "{bare:?}");
    }
}

/// Asserts the hash's value for known input, as jobscheduler's tests pin it. Catches another
/// hash, offset or prime, which would rename every long class and orphan its history.
#[test]
fn the_hash_is_fnv1a_64() {
    assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
}

/// Asserts that a compile of a target is the class `<target> <kind words> build` and a test run
/// of the same target is `<target> <kind words> test`, whatever configuration or content hash
/// its paths carry, and that two builds of the target (other inputs, other configuration) are
/// one class. Catches a test sharing its compile's history, or a class that changes from build
/// to build (and so never learns), such as one that holds the configuration hash.
#[test]
fn a_targets_compile_and_its_test_are_two_classes_stable_across_builds() {
    let compile = |cfg: &str, input: &str| {
        let out = format!("buck-out/v2/art/root/{cfg}/crates/kbf-server/__kbf-server__/lib.rlib");
        SizeClass::of_action(&shape(&["rustc", input, "-o", &out], &[&out]))
    };
    let built = compile(CFG, "src/lib.rs");
    assert_eq!(
        built.as_str(),
        "root.crates.kbf-server.kbf-server.rustc.build"
    );
    assert_eq!(compile("0123456789abcdef", "src/other.rs"), built);
    let binary = format!("buck-out/v2/art/root/{CFG}/crates/kbf-server/__kbf-server__/test");
    let run = SizeClass::of_action(&shape(
        &[&binary, "--test-threads=1"],
        &["buck-out/v2/test/execution/root/0123456789abcdef/fedcba9876543210/default/o"],
    ));
    assert_eq!(
        run.as_str(),
        "crates.kbf-server.__kbf-server__.test.test-6c30c2187d34bac5"
    );
    assert_ne!(run, built);
}

/// Asserts that two actions of one target with different kinds, a Mojo compile of the
/// library and a `run __gate__` writing under the same target, are two classes, each its
/// kind's fallback, and that each keeps its class across two builds (other configuration,
/// other inputs). Catches a class keyed by the target and the test-or-build word alone, which
/// books every gate at the memory of its target's largest compile, and a class that holds a
/// configuration hash or an input path, so never gathers a history.
#[test]
fn a_targets_actions_of_two_kinds_are_two_classes_stable_across_builds() {
    let dir = |cfg: &str| format!("buck-out/v2/art/komira/{cfg}/src/sql/__sql.build__");
    let compile = |cfg: &str, input: &str| {
        let out = format!("{}/sql.mojoc", dir(cfg));
        SizeClass::of_action(&shape(&["mojo_compile", input, "-o", &out], &[&out]))
    };
    let gate = |cfg: &str, input: &str| {
        let out = format!("{}/gate.ok", dir(cfg));
        SizeClass::of_action(&shape(&["run", "__gate__", input, &out], &[&out]))
    };
    let compiled = compile(CFG, "src/sql/plan.mojo");
    let gated = gate(CFG, "src/sql/plan.mojo");
    assert_eq!(
        compiled.as_str(),
        "komira.src.sql.sql.build.mojo_compile.build"
    );
    assert_eq!(compiled.kind(), Some("mojo_compile.build.kind"));
    assert_eq!(
        gated.as_str(),
        "komira.src.sql.sql.build.run.__gate__.build"
    );
    assert_eq!(gated.kind(), Some("run.__gate__.build.kind"));
    assert_ne!(compiled.as_str(), gated.as_str());
    assert_eq!(compile("0123456789abcdef", "src/sql/other.mojo"), compiled);
    assert_eq!(gate("0123456789abcdef", "src/sql/other.mojo"), gated);
}

/// Asserts that an action whose paths name no target is the class of its shape's key, the same
/// for every run of that shape and apart from another shape's, and that such a class meets no
/// target's. Catches every target-less action pooled into one class (the largest of them would
/// size them all), or a class that is not a label value.
#[test]
fn an_action_with_no_target_is_the_class_of_its_shape() {
    let plain = shape(&["cc", "-c", "a.c"], &["out/a.o"]);
    assert_eq!(plain.target, None);
    let class = SizeClass::of_action(&plain);
    assert_eq!(class.as_str(), format!("shape.{}", plain.key));
    assert!(is_label_value(class.as_str()), "{class:?}");
    assert_eq!(
        SizeClass::of_action(&shape(&["cc", "-c", "a.c"], &["out/a.o"])),
        class
    );
    let other = SizeClass::of_action(&shape(&["ld", "a.o"], &["out/a"]));
    assert_ne!(other, class);
    let out = format!("buck-out/v2/art/shape/{CFG}/pkg/__t__/o");
    let named = SizeClass::of_action(&shape(&["cc"], &[&out]));
    assert_eq!(named.as_str(), "shape.pkg.t.cc.build");
}

/// Asserts that a target whose class is long enough to be cut is still a label value, keeps the
/// end of the target's package, its own name, its kind's words and its test-or-build word,
/// then `-` and 16 hex digits; that two kinds of the long target (`cc` and `ld`) and its test
/// binary run as a test and as a build stay four classes; and that none of them is its kind's
/// class or a shape's. Catches a long class the job service refuses, a cut that drops the kind
/// or the test-or-build word so that two of the target's classes meet, and a cut class that
/// lands on a kind's or a shape's history.
#[test]
fn a_long_targets_classes_are_label_values_and_stay_apart() {
    let pkg = "very_long_package_name/".repeat(3);
    let out = format!("buck-out/v2/art/root/{CFG}/komira/crates/{pkg}__integration__/o");
    let built = SizeClass::of_action(&shape(&["cc"], &[&out]));
    let linked = SizeClass::of_action(&shape(&["ld"], &[&out]));
    let binary = format!("buck-out/v2/art/root/{CFG}/komira/crates/{pkg}__integration__/t");
    let run = SizeClass::of_action(&shape(
        &[&binary],
        &["buck-out/v2/test/execution/root/0123456789abcdef/fedcba9876543210/default/o"],
    ));
    let run_built = SizeClass::of_action(&shape(&[&binary], &[&out]));
    let classes = [&built, &linked, &run, &run_built];
    for class in classes {
        assert!(is_label_value(class.as_str()), "{class:?}");
        assert_ne!(class.kind(), Some(class.as_str()), "{class:?}");
        assert!(!class.as_str().starts_with("shape."), "{class:?}");
        let (_, hash) = class.as_str().rsplit_once('-').expect("a hash");
        assert_eq!(hash.len(), 16, "{class:?}");
        assert!(
            hash.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{class:?}"
        );
    }
    for (i, one) in classes.iter().enumerate() {
        for other in &classes[i + 1..] {
            assert_ne!(one.as_str(), other.as_str());
        }
    }
    let kept = |class: &SizeClass| {
        class
            .as_str()
            .rsplit_once('-')
            .expect("a hash")
            .0
            .to_owned()
    };
    assert_eq!(kept(&built), "very_long_package_name.integration.cc.build");
    assert_eq!(kept(&linked), "very_long_package_name.integration.ld.build");
    assert_eq!(kept(&run), "very_long_package_name.__integration__.t.test");
}

/// Asserts that one kind of work is one kind across targets and builds: `zig cc` writing two
/// targets' objects, in two configurations, is `zig.cc.build.kind` for both, a label value,
/// while each target keeps its own class; a program given by its absolute path is the kind of
/// its file name. Catches a kind that holds the target or the configuration (it would learn no
/// faster than the target), and a job sent no kind at all.
#[test]
fn a_kind_is_what_runs_whatever_the_target() {
    let zig = |program: &str, cfg: &str, target: &str| {
        let out = format!("buck-out/v2/art/root/{cfg}/pkg/__{target}__/{target}.o");
        SizeClass::of_action(&shape(&[program, "cc", "-c", "src.c", "-o", &out], &[&out]))
    };
    let one = zig("zig", CFG, "one");
    let two = zig("zig", "0123456789abcdef", "two");
    assert_eq!(one.kind(), Some("zig.cc.build.kind"));
    assert_eq!(two.kind(), one.kind());
    assert_ne!(one.as_str(), two.as_str());
    assert_eq!(zig("/opt/zig/0.15/zig", CFG, "one").kind(), one.kind());
    assert!(is_label_value(one.kind().expect("a kind")));
}

/// Asserts which second word of the program a kind keeps: a subcommand or a flag of letters,
/// digits, `-` and `_` (`env make`, `clang -c`), never one with a `/`, a `.` or an `@`
/// (`cc a.o a.c` is `cc`, `mojo <script>` is `mojo`, `env make <genrule.mk>` is `env make`),
/// while a bare file name is kept (`cc -o out a.c` is `cc out`); and that a tool
/// built under `buck-out` is its own kind, every subcommand of it in one. Catches a kind that
/// keeps a file or script path (one target's, so every target its own kind), and one that
/// drops the subcommand, so `zig cc` and `zig ar` would meet only through the cold size.
#[test]
fn a_kind_keeps_a_subcommand_and_never_a_path() {
    let kind = |argv: &[&str]| {
        SizeClass::of_action(&shape(argv, &["out/o"]))
            .kind()
            .map(str::to_owned)
    };
    let genrule = format!("buck-out/v2/art/root/{CFG}/pkg/__g__/genrule.mk");
    assert_eq!(
        kind(&["env", "make", "-f", &genrule]).as_deref(),
        Some("env.make.build.kind")
    );
    assert_eq!(
        kind(&["clang", "-c", "a.c"]).as_deref(),
        Some("clang.-c.build.kind")
    );
    assert_eq!(
        kind(&["cc", "-o", "a.o", "a.c"]).as_deref(),
        Some("cc.build.kind")
    );
    assert_eq!(
        kind(&["cc", "-o", "out", "a.c"]).as_deref(),
        Some("cc.out.build.kind")
    );
    assert_eq!(
        kind(&["mojo", "prelude/tools/make_comp_db.mojo", "gen"]).as_deref(),
        Some("mojo.build.kind")
    );
    let tool = format!("buck-out/v2/art/prelude/{CFG}/toolchains/__zig_wrapper__/zig");
    assert_eq!(
        kind(&[&tool, "cc", "a.c"]).as_deref(),
        Some("prelude.toolchains.__zig_wrapper__.zig.build.kind")
    );
    assert_eq!(kind(&[&tool, "ar", "a.o"]), kind(&[&tool, "cc", "a.c"]));
}

/// Asserts that a test run and a build of one program are two kinds, as a target's compile and
/// its test are two classes. Catches a test's memory booked for every compile of its kind.
#[test]
fn a_kinds_build_and_its_test_are_two_kinds() {
    let test_out = "buck-out/v2/test/execution/root/0123456789abcdef/fedcba9876543210/default/o";
    let run = SizeClass::of_action(&shape(&["cargo", "test", "--release"], &[test_out]));
    let built = SizeClass::of_action(&shape(&["cargo", "test", "--release"], &["out/o"]));
    assert_eq!(run.kind(), Some("cargo.test.test.kind"));
    assert_eq!(built.kind(), Some("cargo.test.build.kind"));
}

/// Asserts that an action with no arguments, or whose program holds no ASCII letter or digit,
/// has no kind, so its job names no fallback, while it keeps its class. Catches every such
/// action pooled into one kind `build.kind` (the largest of them would size them all).
#[test]
fn an_action_with_no_program_has_no_kind() {
    let none = SizeClass::of_action(&shape(&[], &["out/o"]));
    assert_eq!(none.kind(), None);
    assert!(none.as_str().starts_with("shape."), "{none:?}");
    assert_eq!(
        SizeClass::of_action(&shape(&["日本"], &["out/o"])).kind(),
        None
    );
}

/// Asserts that a kind's class never meets a target's or a shape's: the target `zig//:cc`
/// built by `zig cc` is `zig.cc.zig.cc.build`, and by an action with no program
/// `zig.cc.build`, where `zig cc` is `zig.cc.build.kind`; a program named `shape` is not a
/// shape's class; and a kind long enough to be cut is a label value whose kept part ends in
/// `.kind`, then a hash. Catches a kind whose history merges with a target's or a shape's,
/// which would size the one from the other's runs, and a target's action with no program
/// given a class with an empty kind word.
#[test]
fn a_kind_never_meets_a_targets_or_a_shapes_class() {
    let out = format!("buck-out/v2/art/zig/{CFG}/__cc__/o");
    let bare = SizeClass::of_action(&shape(&[], &[&out]));
    assert_eq!(bare.as_str(), "zig.cc.build");
    assert_eq!(bare.kind(), None);
    let target = SizeClass::of_action(&shape(&["zig", "cc"], &[&out]));
    assert_eq!(target.as_str(), "zig.cc.zig.cc.build");
    assert_eq!(target.kind(), Some("zig.cc.build.kind"));
    let named = SizeClass::of_action(&shape(&["shape"], &["out/o"]));
    assert_eq!(named.kind(), Some("shape.build.kind"));
    assert_ne!(named.kind(), Some(named.as_str()));
    let long = format!(
        "buck-out/v2/art/root/{CFG}/{}__t__/tool",
        "deep_tool_dir/".repeat(6)
    );
    let cut = SizeClass::of_action(&shape(&[&long], &["out/o"]));
    let kind = cut.kind().expect("a kind");
    assert!(is_label_value(kind), "{kind:?}");
    let (head, hash) = kind.rsplit_once('-').expect("a hash");
    assert!(head.ends_with("tool.build.kind"), "{kind:?}");
    assert_eq!(hash.len(), 16, "{kind:?}");
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{kind:?}");
}

/// What a client that sends neither a target nor an action kind sends (Buck2 sends none).
fn none_sent() -> ActionLabel {
    ActionLabel::default()
}

/// What a client sends that names `target` and `mnemonic`.
fn sent(target: Option<&str>, mnemonic: Option<&str>) -> ActionLabel {
    ActionLabel {
        target: target.map(str::to_owned),
        mnemonic: mnemonic.map(str::to_owned),
    }
}

/// A compile, by `program`, of `root//crates/<pkg>:<pkg>` under `buck-out`.
fn compile_of(program: &str, pkg: &str) -> SizeClass {
    let out = format!("buck-out/v2/art/root/{CFG}/crates/{pkg}/__{pkg}__/lib.rlib");
    SizeClass::of_action(&shape(&[program, "src/lib.rs", "-o", &out], &[&out]))
}

/// Asserts that with nothing sent, a build's history key is its target's label, the kind's words
/// and its output path as they are (`root//crates/kbf-server:kbf-server rustc lib.rlib`, against
/// the class `root.crates.kbf-server.kbf-server.rustc.build`), a target's test run is a key of its own
/// (`... test`), and two builds of the target (other configuration, other inputs) are one key.
/// Catches a key written as a label value (lowered, dotted), one that holds a configuration
/// hash and so never repeats, and a test run sharing its compile's history.
#[test]
fn a_history_key_is_the_target_and_kind_as_they_are_and_a_test_is_its_own() {
    let built = compile_of("rustc", "kbf-server");
    assert_eq!(
        built.history_key(&none_sent()).as_deref(),
        Some("root//crates/kbf-server:kbf-server rustc lib.rlib")
    );
    let out = "buck-out/v2/art/root/0123456789abcdef/crates/kbf-server/__kbf-server__/lib.rlib";
    let again = SizeClass::of_action(&shape(&["rustc", "src/other.rs", "-o", out], &[out]));
    assert_eq!(
        again.history_key(&none_sent()),
        built.history_key(&none_sent())
    );
    let mojo = format!("buck-out/v2/art/komira/{CFG}/src/json/__json__/json.mojoc");
    let compiled = SizeClass::of_action(&shape(&["mojo_compile", "a.mojo", "-o", &mojo], &[&mojo]));
    assert_eq!(
        compiled.history_key(&none_sent()).as_deref(),
        Some("komira//src/json:json mojo_compile json.mojoc")
    );
    let binary = format!("buck-out/v2/art/root/{CFG}/crates/kbf-server/__kbf-server__/test");
    let run = SizeClass::of_action(&shape(
        &[&binary, "--test-threads=1"],
        &["buck-out/v2/test/execution/root/0123456789abcdef/fedcba9876543210/default/o"],
    ));
    assert_eq!(
        run.history_key(&none_sent()).as_deref(),
        Some("root//crates/kbf-server:kbf-server root/crates/kbf-server/__kbf-server__/test test")
    );
}

/// Asserts that a target too long for a label value keeps its whole name in the history key,
/// while its class is cut and hashed. Catches the key cut or hashed as the label is, which is
/// what made the farm's logs unreadable.
#[test]
fn a_long_targets_history_key_is_whole_where_its_class_is_cut() {
    let pkg = "very_long_package_name/".repeat(3);
    let out = format!("buck-out/v2/art/root/{CFG}/komira/crates/{pkg}__integration__/o");
    let built = SizeClass::of_action(&shape(&["cc"], &[&out]));
    let key = built.history_key(&none_sent()).expect("a key");
    assert_eq!(
        key,
        format!(
            "root//komira/crates/{}:integration cc o",
            pkg.trim_end_matches('/')
        )
    );
    assert!(built.as_str().len() <= 63 && built.as_str().contains('-'));
}

/// Asserts that an action whose paths name no target, one with no program (no kind) and one
/// whose target is not printable ASCII have no history key of their own: the job is sent none
/// and its class label sizes it. Catches a key invented from the shape's hash, and a key the
/// job service would refuse, which would fail the action.
#[test]
fn an_action_with_no_target_no_kind_or_an_unprintable_target_has_no_key_of_its_own() {
    let no_target = SizeClass::of_action(&shape(&["cc", "-c", "a.c"], &["out/a.o"]));
    assert_eq!(no_target.history_key(&none_sent()), None);
    let out = format!("buck-out/v2/art/root/{CFG}/pkg/__t__/o");
    let no_kind = SizeClass::of_action(&shape(&[], &[&out]));
    assert_eq!(no_kind.history_key(&none_sent()), None);
    let accented = format!("buck-out/v2/art/root/{CFG}/pkg/__été__/o");
    let unprintable = SizeClass::of_action(&shape(&["cc"], &[&accented]));
    assert!(
        unprintable.as_str().starts_with("root.pkg"),
        "{unprintable:?}"
    );
    assert_eq!(unprintable.history_key(&none_sent()), None);
}

/// Asserts that a client that sends both a target and an action kind names the key
/// `<target_id> <action_mnemonic>` as sent, for an action with a key of its own and for one
/// without; that one that sends only one of them, or a pair that is no key (a line break, a
/// byte above ASCII, more than 512 bytes together), leaves the key the paths give; and that a
/// pair of exactly 512 bytes is sent whole. Catches a half-sent pair mixed with the paths' words,
/// a key the job service would refuse, and one cut to fit.
#[test]
fn a_target_and_kind_the_client_sent_name_the_key_when_both_make_one() {
    let built = compile_of("rustc", "kbf-server");
    let own = built.history_key(&none_sent());
    let both = sent(Some("//app/Server:server"), Some("CppCompile"));
    assert_eq!(
        built.history_key(&both).as_deref(),
        Some("//app/Server:server CppCompile")
    );
    let no_target = SizeClass::of_action(&shape(&["cc", "-c", "a.c"], &["out/a.o"]));
    assert_eq!(
        no_target.history_key(&both).as_deref(),
        Some("//app/Server:server CppCompile")
    );
    let longest = format!("//{}:t", "p".repeat(512 - "//:t Compile".len()));
    let at_bound = sent(Some(&longest), Some("Compile"));
    let key = built.history_key(&at_bound).expect("a key");
    assert_eq!((key.len(), key), (512, format!("{longest} Compile")));
    let over = format!("{longest}p");
    for half in [
        sent(Some("//app:server"), None),
        sent(None, Some("CppCompile")),
        sent(Some("//app:ser\nver"), Some("CppCompile")),
        sent(Some("//app:serveré"), Some("CppCompile")),
        sent(Some(&over), Some("Compile")),
    ] {
        assert_eq!(built.history_key(&half), own, "{half:?}");
    }
    assert_eq!(no_target.history_key(&sent(Some("//a:b"), None)), None);
}

/// A buildrules Rust unit's step under `buck-out`: `<cell>//crates/<pkg>:<name>` run by the
/// pinned busybox, as buildrules runs its lint and binary steps.
fn unit_step(cell: &str, pkg: &str, name: &str) -> SizeClass {
    let out = format!("buck-out/v2/art/{cell}/{CFG}/crates/{pkg}/__{name}__/out/diag.json");
    let busybox = format!("buck-out/v2/art/toolchains/{CFG}/__busybox_pin__/busybox");
    SizeClass::of_action(&shape(&[&busybox], &[&out]))
}

/// Asserts that buildrules' Rust target names, as the job store holds them, lose their cargo
/// unit hash and keep the step after it, and that every other name is kept as it is: a hash of
/// another length or case, one not after a crate's `-<version>`, one followed by more than a
/// step of lowercase words, one in the package rather than the name, a label with no `:` (a
/// client's), and names such as `csv_skip3_test_py312` or `owner_embedded` that hold no unit
/// hash. Catches a name whose hash is kept (one class per commit), a step dropped with it (a
/// crate's lint sharing its compile's history), and another target's name cut short.
#[test]
fn a_targets_cargo_unit_hash_is_dropped_and_its_step_kept() {
    let dropped = [
        (
            "kbf//crates/kbf-front:kbf-front-0.1.0_ef71487f6b",
            "kbf//crates/kbf-front:kbf-front-0.1.0",
        ),
        (
            "hostkeeper//crates/hostkeeper-daemon:hostkeeper-daemon-0.1.0_08e791dcab_lint",
            "hostkeeper//crates/hostkeeper-daemon:hostkeeper-daemon-0.1.0_lint",
        ),
        (
            "hostkeeper//crates/hostkeeper-daemon:hostkeeper-daemon-0.1.0_d2ef34af02__bin",
            "hostkeeper//crates/hostkeeper-daemon:hostkeeper-daemon-0.1.0__bin",
        ),
        (
            "kbf//crates/kbf-server:kbf-server-0.1.0_0123456789_typecheck",
            "kbf//crates/kbf-server:kbf-server-0.1.0_typecheck",
        ),
        (
            "tierstore//crates/tierstore:tierstore-0.3.0_c6bd1dadd8_cov__bin",
            "tierstore//crates/tierstore:tierstore-0.3.0_cov__bin",
        ),
        (
            "kbf//crates/kbf-cli:kbf-cli-0.1.0_abcdefabcd_flycheck",
            "kbf//crates/kbf-cli:kbf-cli-0.1.0_flycheck",
        ),
        (
            "jobscheduler//third_party/buildrules:serde_json-1.0.140_7e5eb54bd5",
            "jobscheduler//third_party/buildrules:serde_json-1.0.140",
        ),
        (
            "x//third_party:base64-0.22.1-rc.1+meta_aaaaaaaaaa",
            "x//third_party:base64-0.22.1-rc.1+meta",
        ),
        ("a-1.0_ef71487f6b", "a-1.0"),
        // The last of two: the first is part of the crate's name.
        (
            "x//p:a-1.0_ef71487f6b_b-2.0_0123456789",
            "x//p:a-1.0_ef71487f6b_b-2.0",
        ),
    ];
    for (label, want) in dropped {
        assert_eq!(unit_named(label), want, "{label:?}");
    }
    for kept in [
        "kbf//crates/kbf-server:kbf-server",
        "x//p:a-1.0_ef71487f6",
        "x//p:a-1.0_ef71487f6b1",
        "x//p:a-1.0_EF71487F6B",
        "x//p:a-1.0_ef71487g6b",
        "x//p:a-1.0_ef71487f6b_Lint",
        "x//p:a-1.0_ef71487f6b_lint2",
        "x//p:a-1.0_ef71487f6b_é",
        "x//p:target_ef71487f6b",
        "x//p:-1.0_ef71487f6b",
        "x//p:foo-bar_ef71487f6b",
        "x//p:a-1.0~x_ef71487f6b",
        "x//p:a-_ef71487f6b",
        "x//pkg-1.0_ef71487f6b:t",
        "komira//python/tests:csv_skip3_test_py312",
        "tests//negative/shared_lib:owner_embedded",
        "",
        "x//p:",
    ] {
        assert_eq!(unit_named(kept), kept, "{kept:?}");
    }
}

/// Asserts that two commits' builds of one buildrules Rust unit step, whose target names differ
/// only in the cargo unit hash, have one history key, one class and one kind, the key the name
/// without the hash (`kbf//crates/kbf-front:kbf-front-0.1.0_lint
/// toolchains/__busybox_pin__/busybox out/diag.json`), and that the crate's lint, binary and plain unit stay
/// three keys. Catches the hash kept in the key or the class, which gave every commit's build a
/// key of its own that never gathered the runs a curve needs.
#[test]
fn two_commits_of_one_rust_unit_step_are_one_key_and_one_class() {
    let lint = unit_step("kbf", "kbf-front", "kbf-front-0.1.0_ef71487f6b_lint");
    let next = unit_step("kbf", "kbf-front", "kbf-front-0.1.0_d2ef34af02_lint");
    assert_eq!(
        lint.history_key(&none_sent()).as_deref(),
        Some(
            "kbf//crates/kbf-front:kbf-front-0.1.0_lint toolchains/__busybox_pin__/busybox out/diag.json"
        )
    );
    assert_eq!(next, lint);
    // `kbf.crates.kbf-front.kbf-front-0.1.0_lint.toolchains.__busybox_pin__.busybox.out.build`,
    // cut: its output's first directory, `out`, is a word of it.
    assert_eq!(
        lint.as_str(),
        "toolchains.__busybox_pin__.busybox.out.build-7d84faee5e680dfc"
    );
    assert_eq!(
        lint.kind(),
        Some("toolchains.__busybox_pin__.busybox.build.kind")
    );
    let bin = unit_step("kbf", "kbf-front", "kbf-front-0.1.0_ef71487f6b__bin");
    let unit = unit_step("kbf", "kbf-front", "kbf-front-0.1.0_ef71487f6b");
    let keys = [&lint, &bin, &unit].map(|step| step.history_key(&none_sent()));
    assert_eq!(
        keys.iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "kbf//crates/kbf-front:kbf-front-0.1.0_lint toolchains/__busybox_pin__/busybox out/diag.json",
            "kbf//crates/kbf-front:kbf-front-0.1.0__bin toolchains/__busybox_pin__/busybox out/diag.json",
            "kbf//crates/kbf-front:kbf-front-0.1.0 toolchains/__busybox_pin__/busybox out/diag.json",
        ]
    );
    let test_run = SizeClass::of_action(&Shape {
        test: true,
        ..shape(
            &[&format!(
                "buck-out/v2/art/toolchains/{CFG}/__busybox_pin__/busybox"
            )],
            &[&format!(
                "buck-out/v2/art/kbf/{CFG}/crates/kbf-front/__kbf-front-0.1.0_ef71487f6b_cov__/o"
            )],
        )
    });
    assert_eq!(
        test_run.history_key(&none_sent()).as_deref(),
        Some("kbf//crates/kbf-front:kbf-front-0.1.0_cov toolchains/__busybox_pin__/busybox test o")
    );
    let sent_unit = sent(
        Some("kbf//crates/kbf-front:kbf-front-0.1.0_ef71487f6b_lint"),
        Some("clippy"),
    );
    assert_eq!(
        unit.history_key(&sent_unit).as_deref(),
        Some("kbf//crates/kbf-front:kbf-front-0.1.0_lint clippy")
    );
}

/// A Mojo compile of `komira//src/sdk_exec:sdk_exec` in configuration `cfg`, writing `out`
/// under the target (`ungated/sdk_exec.mojoc`, `tests/<stem>/<stem>`), from `source`.
fn sdk_exec_compile(cfg: &str, out: &str, source: &str) -> SizeClass {
    let path = format!("buck-out/v2/art/komira/{cfg}/src/sdk_exec/__sdk_exec__/{out}");
    SizeClass::of_action(&shape(&["mojo_compile", source, "-o", &path], &[&path]))
}

/// Asserts that the actions of one target that run one program, a Mojo library's compile, two
/// of its test binaries' compiles and one test's coverage compile, have four history keys, each
/// the target, the kind and the action's output path under the target
/// (`komira//src/sdk_exec:sdk_exec mojo_compile cov/tests/test_run_sql_cte/test_run_sql_cte`),
/// and that one action built in another configuration from other inputs, or with buck2's content
/// hash in its path in place of the configuration hash, has the key it had. Catches every compile
/// of a target sharing one history (a test binary's compile of 29 GiB booked as the library's of
/// 300 MiB), and a key that holds a configuration or content hash and so never repeats.
#[test]
fn two_actions_of_one_target_are_two_keys_and_one_action_at_two_commits_is_one() {
    let at = |out: &str| {
        sdk_exec_compile(CFG, out, "a.mojo")
            .history_key(&none_sent())
            .expect("a key")
    };
    let keys = [
        "ungated/sdk_exec.mojoc",
        "tests/test_run_sql_cte/test_run_sql_cte",
        "tests/test_run_sql_q6/test_run_sql_q6",
        "cov/tests/test_run_sql_cte/test_run_sql_cte",
    ]
    .map(at);
    assert_eq!(
        keys,
        [
            "komira//src/sdk_exec:sdk_exec mojo_compile ungated/sdk_exec.mojoc",
            "komira//src/sdk_exec:sdk_exec mojo_compile tests/test_run_sql_cte/test_run_sql_cte",
            "komira//src/sdk_exec:sdk_exec mojo_compile tests/test_run_sql_q6/test_run_sql_q6",
            "komira//src/sdk_exec:sdk_exec mojo_compile cov/tests/test_run_sql_cte/test_run_sql_cte",
        ]
    );
    let out = "cov/tests/test_run_sql_cte/test_run_sql_cte";
    let next_commit = sdk_exec_compile("0123456789abcdef", out, "b.mojo");
    assert_eq!(
        next_commit.history_key(&none_sent()).as_deref(),
        Some(keys[3].as_str())
    );
    let content = "buck-out/v2/art/komira/src/sdk_exec/__sdk_exec__/fedcba9876543210/cov/tests/test_run_sql_cte/test_run_sql_cte";
    let content_mode = SizeClass::of_action(&shape(&["mojo_compile", "-o", content], &[content]));
    assert_eq!(
        content_mode.history_key(&none_sent()).as_deref(),
        Some(keys[3].as_str())
    );
    // The class is the target, the kind and the first directory, the kind the kind alone: the
    // key names the action.
    let cov = sdk_exec_compile(CFG, out, "a.mojo");
    assert_eq!(next_commit.as_str(), cov.as_str());
    assert_eq!(
        next_commit.as_str(),
        "komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build"
    );
    let library = sdk_exec_compile(CFG, "ungated/sdk_exec.mojoc", "a.mojo");
    assert_eq!(next_commit.kind(), library.kind());
}

/// Asserts that a new coverage compile of a target (`cov/tests/test_run_plan_control/...`, never
/// run) is the class of the target's other coverage compiles (`cov/tests/test_run_sql_cte/...`),
/// `komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build`, while each keeps a history key of its
/// own; that the same target's compiles under another first directory (`tests/`, `ungated/`) are
/// classes of their own, and another target's coverage compile another class; and that all of
/// them name the one kind, `mojo_compile.build.kind`, as their fallback. The job service keeps
/// that class's runs as the job's target class, its siblings' history. Catches a new coverage
/// compile whose only history but its own is its kind's (the kind's mostly small compiles, a few
/// GiB, where its siblings hold 16 to 25 GiB), siblings split by their file name, a
/// library compile pooled with its target's test binaries, and the kind dropped as the last
/// fallback.
#[test]
fn a_compile_is_classed_with_its_targets_compiles_under_its_first_directory() {
    let new = sdk_exec_compile(
        CFG,
        "cov/tests/test_run_plan_control/test_run_plan_control",
        "a.mojo",
    );
    let ran = sdk_exec_compile(
        "0123456789abcdef",
        "cov/tests/test_run_sql_cte/test_run_sql_cte",
        "b.mojo",
    );
    assert_eq!(
        new.as_str(),
        "komira.src.sdk_exec.sdk_exec.mojo_compile.cov.build"
    );
    assert_eq!(new.as_str(), ran.as_str());
    assert_ne!(new.history_key(&none_sent()), ran.history_key(&none_sent()));
    let tests = sdk_exec_compile(CFG, "tests/test_run_sql_cte/test_run_sql_cte", "a.mojo");
    let library = sdk_exec_compile(CFG, "ungated/sdk_exec.mojoc", "a.mojo");
    assert_eq!(
        tests.as_str(),
        "komira.src.sdk_exec.sdk_exec.mojo_compile.tests.build"
    );
    assert_eq!(
        library.as_str(),
        "komira.src.sdk_exec.sdk_exec.mojo_compile.ungated.build"
    );
    let other = format!("buck-out/v2/art/komira/{CFG}/src/json/__json__/cov/tests/t/t");
    let other = SizeClass::of_action(&shape(&["mojo_compile", "a.mojo", "-o", &other], &[&other]));
    assert_eq!(
        other.as_str(),
        "komira.src.json.json.mojo_compile.cov.build"
    );
    for class in [&new, &ran, &tests, &library, &other] {
        assert_eq!(class.kind(), Some("mojo_compile.build.kind"), "{class:?}");
    }
}

/// Asserts that a path's first directory is the part before its first `/` when that part is not
/// empty and something follows it, and that a file directly under the target's directory, a path
/// that starts with `/`, a directory with nothing under it and an empty path have none. Catches an
/// empty word in a class, and a file's own name taken as its directory (each file a class).
#[test]
fn a_paths_first_directory_is_a_word_before_more_of_the_path() {
    assert_eq!(first_dir("cov/tests/t/t"), Some("cov"));
    assert_eq!(first_dir("obj/a.o"), Some("obj"));
    for none in ["o", "/o", "obj/", ""] {
        assert_eq!(first_dir(none), None, "{none:?}");
    }
}

/// Asserts that an action with no first directory under its target keeps the class of its target
/// and kind (an output written directly under the target's directory), that one with a first
/// directory names it after the kind, that an action with no program keeps `<target> build`
/// whatever its path, and that one whose target makes no history key (not printable ASCII), whose
/// class is then its own, keeps the class it had. Catches a class split by a file name, the class
/// of a job with no key of its own renamed (its history lost), and a directory word for an action
/// the job service sizes by its label alone.
#[test]
fn an_action_with_no_first_directory_or_no_key_keeps_its_target_and_kind_class() {
    let class = |argv: &[&str], file: &str| {
        let out = format!("buck-out/v2/art/root/{CFG}/pkg/__t__/{file}");
        SizeClass::of_action(&shape(argv, &[&out]))
    };
    assert_eq!(class(&["cc"], "o").as_str(), "root.pkg.t.cc.build");
    assert_eq!(
        class(&["cc"], "obj/a.o").as_str(),
        "root.pkg.t.cc.obj.build"
    );
    assert_eq!(class(&[], "obj/a.o").as_str(), "root.pkg.t.build");
    assert_eq!(class(&[], "obj/a.o").kind(), None);
    let accented = format!("buck-out/v2/art/root/{CFG}/pkg/__été__/obj/a.o");
    let unprintable = SizeClass::of_action(&shape(&["cc"], &[&accented]));
    assert_eq!(unprintable.history_key(&none_sent()), None);
    assert_eq!(unprintable.as_str(), "root.pkg.t.cc.build");
}

/// Asserts that a long target's compiles under two first directories and with none are three
/// classes, each a label value cut to its last words with the hash of its whole name, the first
/// directory and the test-or-build word kept in the cut. Catches a cut that drops the directory,
/// which would pool a long target's coverage compiles with its library's.
#[test]
fn a_long_targets_first_directory_is_kept_where_its_class_is_cut() {
    let pkg = "very_long_package_name/".repeat(3);
    let class = |file: &str| {
        let out = format!("buck-out/v2/art/root/{CFG}/komira/crates/{pkg}__integration__/{file}");
        SizeClass::of_action(&shape(&["cc"], &[&out]))
    };
    let (cov, tests, none) = (class("cov/a/a"), class("tests/a/a"), class("o"));
    assert!(cov.as_str().contains(".cc.cov.build-"), "{cov:?}");
    assert!(tests.as_str().contains(".cc.tests.build-"), "{tests:?}");
    assert!(none.as_str().contains(".cc.build-"), "{none:?}");
    for one in [&cov, &tests, &none] {
        assert!(is_label_value(one.as_str()), "{one:?}");
    }
    assert_eq!(class("cov/b/b").as_str(), cov.as_str());
    assert_ne!(cov.as_str(), tests.as_str());
    assert_ne!(cov.as_str(), none.as_str());
}

/// Asserts that an action with several outputs is keyed by the first of its output paths under
/// its target in path order, whatever order the Command lists them in and whatever it writes
/// outside the target (scratch, another target's directory); that a path under a dynamic action's
/// `__action__<k>__`, under a target in a cell's root package, under a name that holds a `/`, and
/// under an anonymous target's or a BXL function's name is read the same way; and that a test run
/// keeps `test` after its kind, with the path after it. Catches a key that changes with the
/// Command's order of outputs (one action, two histories), one that takes another target's path,
/// and an owner whose directory is not found, which would leave its actions sharing a key.
#[test]
fn an_action_is_keyed_by_its_first_output_under_its_target() {
    let key = |argv: &[&str], outputs: &[&str]| {
        SizeClass::of_action(&shape(argv, outputs)).history_key(&none_sent())
    };
    let own_o = format!("buck-out/v2/art/root/{CFG}/pkg/__t__/obj/b.o");
    let own_d = format!("buck-out/v2/art/root/{CFG}/pkg/__t__/obj/a.d");
    let other = format!("buck-out/v2/art/root/{CFG}/aaa/__u__/a");
    let scratch = "buck-out/v2/tmp/root/pkg/__t__/x";
    let want = Some("root//pkg:t cc obj/a.d".to_owned());
    assert_eq!(key(&["cc"], &[&own_o, &own_d, scratch]), want);
    assert_eq!(key(&["cc"], &[scratch, &own_d, &own_o]), want);
    // The target is `root//aaa:u`, the first in path order: its own output names the key.
    assert_eq!(
        key(&["cc"], &[&own_o, &other]).as_deref(),
        Some("root//aaa:u cc a")
    );
    let cases = [
        (
            format!("buck-out/v2/art/root/{CFG}/pkg/__t__/__action__3__/out.o"),
            "root//pkg:t cc __action__3__/out.o",
        ),
        (
            format!("buck-out/v2/art/root/{CFG}/__t__/o"),
            "root//:t cc o",
        ),
        (
            format!("buck-out/v2/art/root/{CFG}/pkg/__foo/bar__/o"),
            "root//pkg:foo/bar cc o",
        ),
        (
            format!("buck-out/v2/art-anon/root/{CFG}pkg/1a2b3c/__t__/o"),
            "root//pkg:t cc o",
        ),
        (
            format!("buck-out/v2/art-bxl/root/{CFG}/a/b.bxl/__f__/0123456789abc/o"),
            "root//a/b.bxl:f cc o",
        ),
    ];
    for (out, want) in cases {
        assert_eq!(key(&["cc"], &[&out]).as_deref(), Some(want), "{out}");
    }
    let run = SizeClass::of_action(&Shape {
        test: true,
        ..shape(&["cc"], &[&own_o])
    });
    assert_eq!(
        run.history_key(&none_sent()).as_deref(),
        Some("root//pkg:t cc test obj/b.o")
    );
}

/// Asserts that a key with its path that would pass 512 bytes, or hold a byte that is not
/// printable ASCII, and that of an output that is the target's directory itself (no path under
/// it), is the target and the kind alone, and that one of exactly 512 bytes is sent
/// whole. Catches an action sent no key (sized by its kind) only because its path is long, and a
/// key the job service would refuse, which would fail the action.
#[test]
fn a_key_too_long_or_unprintable_with_its_path_is_the_target_and_kind() {
    let prefix = "root//pkg:t cc ";
    let key = |file: &str| {
        let out = format!("buck-out/v2/art/root/{CFG}/pkg/__t__/{file}");
        SizeClass::of_action(&shape(&["cc"], &[&out])).history_key(&none_sent())
    };
    let longest = "p".repeat(512 - prefix.len());
    assert_eq!(key(&longest), Some(format!("{prefix}{longest}")));
    assert_eq!(
        key(&format!("{longest}p")).as_deref(),
        Some("root//pkg:t cc")
    );
    assert_eq!(key("été.o").as_deref(), Some("root//pkg:t cc"));
    assert_eq!(key("a\nb").as_deref(), Some("root//pkg:t cc"));
    assert_eq!(key("").as_deref(), Some("root//pkg:t cc"));
}

/// Asserts that a buildrules Rust unit's output paths, which repeat its target's name, lose the
/// cargo unit hash with the name (`kbf-front-0.1.0_ef71487f6b/libkbf_front.rlib` is
/// `kbf-front-0.1.0/libkbf_front.rlib`, `kbf-front-0.1.0_ef71487f6b_lint.passed` is
/// `kbf-front-0.1.0_lint.passed`), so two commits' builds of one unit are one key, and that a hex
/// word in a path that is not the target's name is kept. Catches the unit hash kept in the path, which would give every commit's
/// build of a crate a key of its own that never gathers runs.
#[test]
fn a_rust_units_paths_lose_the_cargo_unit_hash_with_its_name() {
    let key = |name: &str, out: &str| {
        let path = format!("buck-out/v2/art/kbf/{CFG}/crates/kbf-front/__{name}__/{out}");
        SizeClass::of_action(&shape(&["rustc"], &[&path])).history_key(&none_sent())
    };
    let rlib = |hash: &str| {
        key(
            &format!("kbf-front-0.1.0_{hash}"),
            &format!("kbf-front-0.1.0_{hash}/libkbf_front.rlib"),
        )
    };
    assert_eq!(
        rlib("ef71487f6b").as_deref(),
        Some("kbf//crates/kbf-front:kbf-front-0.1.0 rustc kbf-front-0.1.0/libkbf_front.rlib")
    );
    assert_eq!(rlib("d2ef34af02"), rlib("ef71487f6b"));
    assert_eq!(
        key(
            "kbf-front-0.1.0_ef71487f6b_lint",
            "kbf-front-0.1.0_ef71487f6b_lint.passed"
        )
        .as_deref(),
        Some("kbf//crates/kbf-front:kbf-front-0.1.0_lint rustc kbf-front-0.1.0_lint.passed")
    );
    assert_eq!(
        key("t", "ef71487f6b/o").as_deref(),
        Some("kbf//crates/kbf-front:t rustc ef71487f6b/o")
    );
}
