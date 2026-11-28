//! Tests of `cargo xtask mutate`: the scanner on the tricky cases, each kind
//! of change with its exact text, the sampling, the options, the report,
//! the copy, and a run on the fixture crate in `xtask/tests/data`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::kinds::{self, Kind, changes, nudged};
use super::mirror::{self, Mirror};
use super::process::{self, TestProgram};
use super::scan::{Source, Tok, tokens};
use super::{
    Job, Mutation, Options, Stopped, Verdict, describe, duration_text, execute, is_test_file,
    module_declarations, mutations_in, package_files, parse, sample, summary, target,
    workspace_packages,
};

/// `text` with each change of `kind` made, one at a time.
fn mutated(text: &str, kind: Kind) -> Vec<String> {
    changes(text)
        .expect("scans")
        .into_iter()
        .filter(|change| change.kind == kind)
        .map(|change| {
            format!(
                "{}{}{}",
                &text[..change.start],
                change.replacement,
                &text[change.end..]
            )
        })
        .collect()
}

/// The kinds of every change in `text`.
fn kinds_in(text: &str) -> Vec<&'static str> {
    changes(text)
        .expect("scans")
        .into_iter()
        .map(|change| change.kind.name())
        .collect()
}

// The scanner.

#[test]
fn comments_are_not_code() {
    let text = "// a < b\n/// a == b\n//! a + b\n/* a < b /* nested a > b */ still a != b */\n\
                /** doc a && b */ fn f() {}\n";
    assert_eq!(kinds_in(text), Vec::<&str>::new());
    // Code after a nested comment is found again.
    assert_eq!(
        kinds_in("fn f(a: u8) -> bool { /* /* */ a < 1 */ a == 2 }"),
        ["compare", "int", "int"]
    );
}

#[test]
fn strings_in_every_form_are_not_code() {
    let text = r####"fn f() {
        let a = "a < b \" == ";
        let b = r"a < b";
        let c = r#"a "< b" == c"#;
        let d = r##"a "# < b"##;
        let e = b"a + b";
        let g = br#"a - b"#;
        let h = c"a * b";
        let i = cr#"a / b"#;
        let j = '<';
        let k = b'+';
        let l = '\'';
        let m = '\\';
        let n = '\u{3c}';
        let o = "multi
            line < string";
    }"####;
    assert_eq!(kinds_in(text), Vec::<&str>::new());
    let literals = tokens(text)
        .expect("scans")
        .into_iter()
        .filter(|token| token.kind == Tok::Literal)
        .count();
    assert_eq!(literals, 14);
}

#[test]
fn a_lifetime_is_not_a_character() {
    let text = "fn f<'a>(x: &'a u8, c: char) -> bool { 'outer: loop { break 'outer; } \
                c == 'a' && *x < 3 }";
    let found = tokens(text).expect("scans");
    let kinds: Vec<Tok> = found
        .iter()
        .filter(|token| text[token.start..token.end].starts_with('\''))
        .map(|token| token.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            Tok::Lifetime,
            Tok::Lifetime,
            Tok::Lifetime,
            Tok::Lifetime,
            Tok::Literal
        ]
    );
    assert_eq!(
        kinds_in(text),
        ["compare", "logic", "compare", "int", "int"]
    );
}

#[test]
fn a_raw_identifier_is_a_name() {
    let text = "fn f(r#type: u8) -> u8 { r#type + 1 }";
    assert_eq!(kinds_in(text), ["arith", "int", "int"]);
}

#[test]
fn an_unterminated_comment_or_string_is_refused() {
    for text in [
        "fn f() { /* /* */ }",
        "fn f() { \"a }",
        "fn f() { r#\"a\" }",
        "fn f() { (",
    ] {
        assert!(Source::new(text).is_err(), "{text}");
    }
    let error = Source::new("fn a() {}\nfn f() {\n  \"open\n}\n")
        .err()
        .expect("refused");
    assert_eq!(error, "line 3: a string that does not end");
}

#[test]
fn test_modules_and_tests_are_skipped() {
    let text = "#[cfg(test)]\nmod tests {\n    fn f() -> bool { 1 + 2 == 3 }\n}\n\
                #[test]\n#[should_panic]\nfn t() { assert!(1 < 2); }\n\
                #[cfg(test)]\nmod more;\n\
                #[cfg(not(test))]\nfn g() -> bool { true }\n";
    assert_eq!(kinds_in(text), ["bool"]);
    // A statement under `#[cfg(test)]` inside a function.
    let text = "fn f() -> u8 {\n    #[cfg(test)]\n    let a = 1;\n    2\n}\n";
    assert_eq!(mutated(text, Kind::Int).len(), 2);
    // An inner `#![cfg(test)]` makes the whole file test code.
    assert_eq!(
        kinds_in("#![cfg(test)]\nfn f() -> bool { true }\n"),
        Vec::<&str>::new()
    );
}

#[test]
fn attributes_are_not_code() {
    let text = "#[repr(align(16))]\nstruct S;\n#![allow(dead_code)]\n#[inline(always)]\n\
                #[cfg(any(target_arch = \"x86_64\", feature = \"a\"))]\nfn f() -> u8 { 7 }\n";
    assert_eq!(kinds_in(text), ["int", "int"]);
}

#[test]
fn const_assertions_are_skipped_but_constants_are_not() {
    let text = "const _: () = assert!(SIZE == 4 && 1 < 2);\nconst CHECK: () = assert!(1 == 1);\n\
                fn f() { const { assert!(2 > 1) }; }\nconst X: u8 = 3;\n";
    assert_eq!(kinds_in(text), ["int", "int"]);
    // A `const fn` is code.
    assert_eq!(
        kinds_in("const fn f(a: u8) -> bool { a > 1 }"),
        ["compare", "int", "int"]
    );
}

#[test]
fn signatures_and_type_items_are_not_code() {
    let text = "struct S { a: [u8; 4], b: Vec<u8> }\nenum E { A = 1, B = 2 }\n\
                type T = [u8; 16];\nuse a::{b, c};\ntrait X: Y + Z {}\n\
                impl<T: Into<u64> + Copy> X for S where T: Send + 'static {}\n\
                fn f<const N: usize>(x: [u8; 8], y: impl Fn(u8) -> bool + Send) -> Option<u8> \
                where u8: Copy { None }\n";
    assert_eq!(kinds_in(text), Vec::<&str>::new());
}

#[test]
fn generics_and_arrows_are_not_comparisons() {
    let text = "fn f(x: &[u8]) -> bool {\n    let v: Vec<Vec<u8>> = Vec::new();\n    \
                let w = x.iter().collect::<Vec<_>>();\n    let r: Result<Option<u8>, E> = Ok(None);\n    \
                let z = size_of::<u64>() < 8;\n    let c = |a: u8| -> u8 { a };\n    \
                match v.len() { 0 => true, _ => x.len() > v.len() }\n}\n";
    assert_eq!(
        mutated(text, Kind::Compare),
        [
            text.replace("size_of::<u64>() < 8", "size_of::<u64>() <= 8"),
            text.replace("x.len() > v.len()", "x.len() >= v.len()"),
        ]
    );
    // A constant in capitals compares; a type opens generics.
    let text = "fn f(a: u8) -> bool { MAX < a && Kind::A < a }";
    assert_eq!(
        mutated(text, Kind::Compare),
        ["fn f(a: u8) -> bool { MAX <= a && Kind::A < a }"]
    );
}

#[test]
fn numbers_are_told_apart_from_ranges_fields_and_exponents() {
    // A range's ends are integers, not `0.` and `.5`.
    let text = "fn f() { for i in 0..5 {} }";
    assert_eq!(
        mutated(text, Kind::Int),
        [
            "fn f() { for i in 1..5 {} }",
            "fn f() { for i in 0..6 {} }",
            "fn f() { for i in 0..4 {} }",
        ]
    );
    // An exponent with a sign belongs to its float; only the `+` between
    // the two floats is an operator.
    assert_eq!(
        mutated("fn f() -> f64 { 1e+5 + 2.5e-3 }", Kind::Arith),
        ["fn f() -> f64 { 1e+5 - 2.5e-3 }"]
    );
    assert_eq!(kinds_in("fn f() -> f32 { 1f32 * 2.0 }"), ["arith"]);
    // Hexadecimal, octal and binary literals are integers.
    assert_eq!(
        mutated("fn f() -> u8 { 0x0F | 0o7 | 0b1 }", Kind::Int),
        [
            "fn f() -> u8 { 0x10 | 0o7 | 0b1 }",
            "fn f() -> u8 { 0x0E | 0o7 | 0b1 }",
            "fn f() -> u8 { 0x0F | 0o10 | 0b1 }",
            "fn f() -> u8 { 0x0F | 0o6 | 0b1 }",
            "fn f() -> u8 { 0x0F | 0o7 | 0b10 }",
            "fn f() -> u8 { 0x0F | 0o7 | 0b0 }",
        ]
    );
    // A one-letter raw identifier is one name.
    let text = "fn f() { r#a + 1 }";
    let names: Vec<&str> = tokens(text)
        .expect("scans")
        .iter()
        .filter(|token| token.kind == Tok::Ident)
        .map(|token| &text[token.start..token.end])
        .collect();
    assert_eq!(names, ["fn", "f", "r#a"]);
    assert_eq!(kinds_in(""), Vec::<&str>::new());
}

#[test]
fn macro_definitions_and_function_pointer_types_are_told_apart() {
    // A macro's definition is not code; what follows it is.
    let text = "fn f() -> bool { macro_rules! m ( () => { 1 + 2 } ); true }";
    assert_eq!(kinds_in(text), ["bool"]);
    // A function pointer type does not start a signature.
    let text = "fn f() { let g: fn(u8) -> u8 = pick(a + 1); }";
    assert_eq!(mutated(text, Kind::Arith), [text.replace("a + 1", "a - 1")]);
    // `<<` can open two generic argument lists at once.
    let text = "fn f() -> bool { let x = Vec::<<T as Tr>::A>::new(); a < b }";
    assert_eq!(kinds_in(text), ["compare"]);
    // `const _` of any type is an assertion.
    assert_eq!(kinds_in("const _: bool = 1 < 2;\n"), Vec::<&str>::new());
}
// The kinds of change, with their exact text.

#[test]
fn comparisons_are_swapped_for_their_neighbours() {
    let text = "fn f(a: u8) { g(a < 1, a <= 1, a > 1, a >= 1, a == 1, a != 1) }";
    assert_eq!(
        mutated(text, Kind::Compare),
        [
            "fn f(a: u8) { g(a <= 1, a <= 1, a > 1, a >= 1, a == 1, a != 1) }",
            "fn f(a: u8) { g(a < 1, a < 1, a > 1, a >= 1, a == 1, a != 1) }",
            "fn f(a: u8) { g(a < 1, a <= 1, a >= 1, a >= 1, a == 1, a != 1) }",
            "fn f(a: u8) { g(a < 1, a <= 1, a > 1, a > 1, a == 1, a != 1) }",
            "fn f(a: u8) { g(a < 1, a <= 1, a > 1, a >= 1, a != 1, a != 1) }",
            "fn f(a: u8) { g(a < 1, a <= 1, a > 1, a >= 1, a == 1, a == 1) }",
        ]
    );
}

#[test]
fn arithmetic_is_swapped_but_not_signs_or_dereferences() {
    let text = "fn f(a: u8, p: &u8) -> u8 { a + b - c * d / e + -a + *p }";
    assert_eq!(
        mutated(text, Kind::Arith),
        [
            "fn f(a: u8, p: &u8) -> u8 { a - b - c * d / e + -a + *p }",
            "fn f(a: u8, p: &u8) -> u8 { a + b + c * d / e + -a + *p }",
            "fn f(a: u8, p: &u8) -> u8 { a + b - c / d / e + -a + *p }",
            "fn f(a: u8, p: &u8) -> u8 { a + b - c * d * e + -a + *p }",
            "fn f(a: u8, p: &u8) -> u8 { a + b - c * d / e - -a + *p }",
            "fn f(a: u8, p: &u8) -> u8 { a + b - c * d / e + -a - *p }",
        ]
    );
    let text = "fn f() { a += 1; b -= 1; c *= 2; d /= 2; let p: *const u8 = q; }";
    assert_eq!(
        mutated(text, Kind::Arith),
        [
            "fn f() { a -= 1; b -= 1; c *= 2; d /= 2; let p: *const u8 = q; }",
            "fn f() { a += 1; b += 1; c *= 2; d /= 2; let p: *const u8 = q; }",
            "fn f() { a += 1; b -= 1; c /= 2; d /= 2; let p: *const u8 = q; }",
            "fn f() { a += 1; b -= 1; c *= 2; d *= 2; let p: *const u8 = q; }",
        ]
    );
}

#[test]
fn checked_wrapping_and_saturating_methods_are_swapped() {
    let text = "fn f() { a.checked_add(b).wrapping_mul(c); u8::saturating_sub(a, b); \
                a.checked_rem(b); checked_add(a); }";
    assert_eq!(
        mutated(text, Kind::Method),
        [
            text.replacen("checked_add(b)", "checked_sub(b)", 1),
            text.replacen("wrapping_mul", "wrapping_div", 1),
            text.replacen("saturating_sub", "saturating_add", 1),
        ]
    );
}

#[test]
fn and_and_or_are_swapped_but_not_references_or_closures() {
    let text = "fn f(x: &&u8) -> bool { let g = || a; let r = &&b; a && b || c }";
    assert_eq!(
        mutated(text, Kind::Logic),
        [
            "fn f(x: &&u8) -> bool { let g = || a; let r = &&b; a || b || c }",
            "fn f(x: &&u8) -> bool { let g = || a; let r = &&b; a && b && c }",
        ]
    );
}

#[test]
fn true_and_false_are_swapped() {
    assert_eq!(
        mutated("fn f() { g(true, false) }", Kind::Bool),
        ["fn f() { g(false, false) }", "fn f() { g(true, true) }"]
    );
}

#[test]
fn a_negation_is_removed_but_not_a_macro_bang_or_not_equal() {
    let text = "fn f() { if !a && b != c { vec![1]; } let m = !0u8; }";
    assert_eq!(
        mutated(text, Kind::Not),
        [
            "fn f() { if a && b != c { vec![1]; } let m = !0u8; }",
            "fn f() { if !a && b != c { vec![1]; } let m = 0u8; }",
        ]
    );
}

#[test]
fn integers_are_nudged_in_their_own_base() {
    assert_eq!(nudged("0", 1).as_deref(), Some("1"));
    assert_eq!(nudged("0", -1), None);
    assert_eq!(nudged("7", 1).as_deref(), Some("8"));
    assert_eq!(nudged("7", -1).as_deref(), Some("6"));
    assert_eq!(nudged("1_000", 1).as_deref(), Some("1001"));
    // Decimal literals keep no leading zero.
    assert_eq!(nudged("10", -1).as_deref(), Some("9"));
    assert_eq!(nudged("0x0F_u8", 1).as_deref(), Some("0x10u8"));
    assert_eq!(nudged("0x0F_u8", -1).as_deref(), Some("0x0Eu8"));
    assert_eq!(nudged("0x010", -1).as_deref(), Some("0x00f"));
    assert_eq!(nudged("0b10", -1).as_deref(), Some("0b01"));
    assert_eq!(nudged("0o17usize", 1).as_deref(), Some("0o20usize"));
    assert_eq!(nudged("255u8", 1).as_deref(), Some("256u8"));
    let max = u128::MAX.to_string();
    assert_eq!(nudged(&max, 1), None);
    let text = "fn f() { let a = 0; let b = 7u8; }";
    assert_eq!(
        mutated(text, Kind::Int),
        [
            "fn f() { let a = 1; let b = 7u8; }",
            "fn f() { let a = 0; let b = 8u8; }",
            "fn f() { let a = 0; let b = 6u8; }",
        ]
    );
}

#[test]
fn integers_in_types_lengths_fields_and_attributes_are_left_alone() {
    let text = "#[repr(align(8))]\nfn f(t: (u8, u8)) -> u8 { let a: [u8; 4] = [9; 4]; \
                let b = t.0; let c = 1.5; let d = Foo::<3>::new(); let e: Vec<[u8; 2]> = v; 5 }";
    assert_eq!(
        mutated(text, Kind::Int),
        [
            text.replacen("[9; 4]", "[10; 4]", 1),
            text.replacen("[9; 4]", "[8; 4]", 1),
            text.replacen("v; 5 }", "v; 6 }", 1),
            text.replacen("v; 5 }", "v; 4 }", 1),
        ]
    );
}

#[test]
fn shifts_are_swapped() {
    let text = "fn f() -> Vec<Vec<u8>> { a << 1; b >> 2; c <<= 1; d >>= 1; }";
    assert_eq!(
        mutated(text, Kind::Shift),
        [
            text.replacen("a << 1", "a >> 1", 1),
            text.replacen("b >> 2", "b << 2", 1),
            text.replacen("c <<= 1", "c >>= 1", 1),
            text.replacen("d >>= 1", "d <<= 1", 1),
        ]
    );
}

#[test]
fn a_guard_clause_is_removed() {
    // A condition in brackets is still a condition.
    assert_eq!(
        mutated("fn f() -> u8 { if (a || b) { return 1; } 2 }", Kind::Guard),
        ["fn f() -> u8 {  2 }"]
    );
    let text = "fn f(x: u8) -> Result<u8, E> {\n    if x == 0 {\n        return Err(E);\n    }\n    \
                Ok(x)\n}\n";
    assert_eq!(
        mutated(text, Kind::Guard),
        ["fn f(x: u8) -> Result<u8, E> {\n    \n    Ok(x)\n}\n"]
    );
    // Not a guard: an `else`, a `?` in the condition, an `else if`, two
    // statements, a value rather than a statement.
    for text in [
        "fn f() -> u8 { if x { return 1; } else { 2 } }",
        "fn f() -> u8 { if g(x)? { return 1; } 2 }",
        "fn f() -> u8 { if g(h()?) { return 1; } 2 }",
        "fn f() -> u8 { if y { 0 } else if x { return 1; } 2 }",
        "fn f() -> u8 { if x { a(); return 1; } 2 }",
        "fn f() -> u8 { let a = if x { return 1; } ; 2 }",
    ] {
        assert_eq!(mutated(text, Kind::Guard), Vec::<String>::new(), "{text}");
    }
}

#[test]
fn an_early_error_return_is_removed_unless_it_is_the_whole_guard() {
    let text = "fn f() -> Result<(), E> { if x { log(); return Err(E::A); } if y { return Err(E::B); } \
                match z { None => return Err(E::C), _ => {} } Ok(()) }";
    assert_eq!(
        mutated(text, Kind::Return),
        [text.replacen("log(); return Err(E::A); }", "log();  }", 1)]
    );
    assert_eq!(
        mutated("fn f() -> Option<u8> { g(); return None; }", Kind::Return),
        ["fn f() -> Option<u8> { g();  }"]
    );
}

#[test]
fn every_kind_has_a_name_it_is_found_by() {
    for kind in kinds::KINDS {
        assert_eq!(Kind::named(kind.name()), Some(kind));
    }
    assert_eq!(Kind::named("swap"), None);
}

#[test]
fn a_mutation_shows_its_line_before_and_after() {
    let text = "fn f(a: u8) -> bool {\n    a < 1\n}\n";
    let found = mutations_in("x/src/a.rs", text).expect("scans");
    assert_eq!(found[0].line, 2);
    assert_eq!(found[0].before, "a < 1");
    assert_eq!(found[0].after, "a <= 1");
    assert_eq!(
        describe(&found[0]),
        "x/src/a.rs:2 compare: `a < 1` -> `a <= 1`"
    );
    // A removal over several lines shows its first and last line.
    let text = "fn f() -> u8 {\n    if x {\n        return 1;\n    }\n    2\n}\n";
    let guard = mutations_in("a.rs", text)
        .expect("scans")
        .into_iter()
        .find(|m| m.change.kind == Kind::Guard)
        .expect("a guard");
    assert_eq!(
        describe(&guard),
        "a.rs:2 guard: `if x { ... }` -> (nothing)"
    );
}

// Sampling.

#[test]
fn a_sample_is_repeatable_and_in_order() {
    let first = sample(100, 10, 7);
    assert_eq!(first, sample(100, 10, 7), "the same seed, the same sample");
    assert_eq!(first.len(), 10);
    assert!(first.windows(2).all(|pair| pair[0] < pair[1]), "{first:?}");
    assert!(first.iter().all(|index| *index < 100));
    assert_ne!(first, sample(100, 10, 8), "another seed, another sample");
    assert_eq!(
        sample(5, 10, 7),
        [0, 1, 2, 3, 4],
        "a limit past the count takes all"
    );
    assert_eq!(sample(0, 3, 1), Vec::<usize>::new());
    // Pinned, so that a change to the sampling shows.
    assert_eq!(sample(20, 4, 1), [1, 3, 10, 14]);
}

// The options.

#[test]
fn the_options_are_read() {
    let options = parse(&[
        "--package",
        "bismuth-timers",
        "--test",
        "--package xtask \"kernel physical\"",
        "--only",
        "compare,int",
        "--limit",
        "5",
        "--seed",
        "9",
        "--timeout",
        "30",
        "--list",
    ])
    .expect("read");
    assert_eq!(
        options,
        Options {
            package: Some("bismuth-timers".into()),
            test: Some(vec![
                "--package".into(),
                "xtask".into(),
                "kernel physical".into()
            ]),
            only: vec![Kind::Compare, Kind::Int],
            limit: Some(5),
            seed: Some(9),
            timeout: Some(Duration::from_secs(30)),
            list: true,
            ..Options::default()
        }
    );
    let lines = parse(&["--file", "a.rs", "--lines", "3-9"]).expect("read");
    assert_eq!(lines.lines, Some((3, 9)));
}

#[test]
fn a_usage_mistake_is_refused() {
    for (args, message) in [
        (&[][..], "give --package <name> or --file <path>"),
        (&["--package"][..], "--package needs a value"),
        (
            &["--package", "a", "--package", "b"][..],
            "--package is given twice",
        ),
        (
            &["--package", "a", "--limit", "x"][..],
            "--limit takes a whole number, not \"x\"",
        ),
        (
            &["--package", "a", "--limit", "0"][..],
            "--limit must be at least 1",
        ),
        (
            &["--package", "a", "--lines", "1-2"][..],
            "--lines needs --file",
        ),
        (
            &["--file", "a.rs", "--lines", "5-2"][..],
            "--lines 5-2: give a first line from 1 up to the last",
        ),
        (
            &["--package", "a", "--seed", "3"][..],
            "--seed picks a sample, so it needs --limit",
        ),
        (&["--package", "a", "--frob"][..], "--frob needs a value"),
        (
            &["--package", "a", "--frob", "x"][..],
            "unknown argument \"--frob\"",
        ),
        (
            &["--package", "a", "--timeout", "0"][..],
            "--timeout must be at least 1",
        ),
    ] {
        assert_eq!(parse(args), Err(message.to_string()), "{args:?}");
    }
    let error = parse(&["--package", "a", "--only", "swap"]).expect_err("refused");
    assert!(
        error.starts_with("--only: no kind \"swap\"; the kinds are compare, arith"),
        "{error}"
    );
}

// What is mutated.

#[test]
fn test_files_are_told_apart() {
    assert!(is_test_file("timers/src/tests.rs"));
    assert!(is_test_file("elf/src/place/tests.rs"));
    assert!(is_test_file("xtask/tests/data/x/src/lib.rs"));
    assert!(!is_test_file("timers/src/rate.rs"));
    assert!(!is_test_file("xtask/src/mutate/scan.rs"));
}

#[test]
fn module_declarations_are_read_with_their_paths() {
    let text = "mod a;\npub mod b;\npub(crate) mod c;\n#[cfg(test)]\nmod tests;\n\
                #[cfg(test)]\n#[path = \"../../kernel/src/x.rs\"]\nmod kernel_x;\nmod inline { mod d; }\n";
    let found: Vec<(String, Option<String>, bool)> = module_declarations(text)
        .expect("scans")
        .into_iter()
        .map(|d| (d.name, d.path, d.test_only))
        .collect();
    assert_eq!(
        found,
        [
            ("a".into(), None, false),
            ("b".into(), None, false),
            ("c".into(), None, false),
            ("tests".into(), None, true),
            (
                "kernel_x".into(),
                Some("../../kernel/src/x.rs".into()),
                true
            ),
        ]
    );
}

#[test]
fn a_package_is_its_non_test_modules() {
    let root = crate::root();
    let packages = workspace_packages(&root).expect("reads");
    let find = |name: &str| {
        packages
            .iter()
            .find(|package| package.name == name)
            .expect("a package")
    };
    let (files, _) = package_files(&root, find("bismuth-timers")).expect("lists");
    assert_eq!(
        files,
        [
            "timers/src/hpet.rs",
            "timers/src/lib.rs",
            "timers/src/pit.rs",
            "timers/src/rate.rs",
            "timers/src/tsc.rs"
        ]
    );
    let (files, tested) = package_files(&root, find("xtask")).expect("lists");
    assert!(
        files.contains(&"xtask/src/mutate/scan.rs".to_string()),
        "{files:?}"
    );
    assert!(
        files.contains(&"xtask/src/host.rs".to_string()),
        "{files:?}"
    );
    for test_only in [
        "xtask/src/mutate/tests.rs",
        "xtask/src/check_tests.rs",
        "xtask/src/skills.rs",
    ] {
        assert!(!files.contains(&test_only.to_string()), "{test_only}");
    }
    assert!(
        tested.contains(&(
            "kernel/src/physical.rs".to_string(),
            "kernel_physical".to_string()
        )),
        "{tested:?}"
    );
}

#[test]
fn a_file_or_package_chooses_its_tests() {
    let root = crate::root();
    let visible = crate::map_rows::repository_files(&root).expect("lists");
    let choose = |package: Option<&str>, file: Option<&str>| {
        let options = Options {
            package: package.map(str::to_string),
            file: file.map(|file| root.join(file).display().to_string()),
            ..Options::default()
        };
        target(&root, &options, &visible).map(|target| (target.files, target.tests.join(" ")))
    };
    assert_eq!(
        choose(None, Some("timers/src/rate.rs")),
        Ok((
            vec!["timers/src/rate.rs".into()],
            "--package bismuth-timers".into()
        ))
    );
    // Kernel code is tested through xtask, under its module's name.
    assert_eq!(
        choose(None, Some("kernel/src/physical.rs")),
        Ok((
            vec!["kernel/src/physical.rs".into()],
            "--package xtask kernel_physical".into()
        ))
    );
    assert_eq!(
        choose(Some("bismuth-timers"), None).map(|(files, tests)| (files.len(), tests)),
        Ok((5, "--package bismuth-timers".into()))
    );
    for (package, file, message) in [
        (None, Some("timers/src/tests.rs"), "is test-only"),
        (
            None,
            Some("xtask/src/check_tests.rs"),
            "is not reached from the crate root of xtask",
        ),
        (
            Some("bismuth-timers"),
            Some("gpt/src/lib.rs"),
            "is not in the package bismuth-timers",
        ),
        (
            Some("bismuth-nothing"),
            None,
            "no package \"bismuth-nothing\"",
        ),
        (None, Some("docs/map.md"), "is not a Rust file"),
        (None, Some("timers/src/nothing.rs"), "--file"),
    ] {
        let error = choose(package, file).expect_err("refused");
        assert!(error.contains(message), "{file:?}: {error}");
    }
    // `--test` replaces the tests.
    let options = Options {
        package: Some("bismuth-gpt".into()),
        test: Some(vec!["--package".into(), "xtask".into()]),
        ..Options::default()
    };
    assert_eq!(
        target(&root, &options, &visible).map(|target| target.tests),
        Ok(vec!["--package".to_string(), "xtask".to_string()])
    );
}
// The test runner.

#[test]
fn test_arguments_are_split_between_cargo_and_the_tests() {
    let words = process::words("--package xtask kernel_physical -- --ignored \"a b\"");
    assert_eq!(
        words,
        [
            "--package",
            "xtask",
            "kernel_physical",
            "--",
            "--ignored",
            "a b"
        ]
    );
    let (cargo, tests) = process::split_test_arguments(&words);
    assert_eq!(cargo, ["--package", "xtask"]);
    assert_eq!(tests, ["kernel_physical", "--ignored", "a b"]);
    assert_eq!(process::words(""), Vec::<String>::new());
    assert_eq!(process::words("  a   b "), ["a", "b"]);
    assert_eq!(process::words("\"\""), [""]);
    let words = process::words("-p a --features x,y --lib filter");
    let (cargo, tests) = process::split_test_arguments(&words);
    assert_eq!(cargo, ["-p", "a", "--features", "x,y", "--lib"]);
    assert_eq!(tests, ["filter"]);
}

#[test]
fn test_programs_are_read_from_cargo_json() {
    let lines = concat!(
        r#"{"reason":"compiler-artifact","package_id":"p","manifest_path":"/r/timers/Cargo.toml","target":{"kind":["lib"],"name":"t","test":true},"profile":{"opt_level":"0","test":true},"executable":"C:\\r\\target\\debug\\deps\\t-1.exe","fresh":false}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/r/x/Cargo.toml","target":{"kind":["bin"],"test":true},"profile":{"opt_level":"0","test":false},"executable":"/r/target/debug/x","fresh":true}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/r/y/Cargo.toml","target":{"kind":["lib"],"test":true},"profile":{"test":true},"executable":null}"#,
        "\n",
        r#"{"reason":"build-finished","success":true}"#,
    );
    assert_eq!(
        process::test_programs(lines),
        [TestProgram {
            path: PathBuf::from(r"C:\r\target\debug\deps\t-1.exe"),
            folder: PathBuf::from("/r/timers"),
        }]
    );
}

#[test]
fn the_first_failing_test_is_named() {
    let output = "running 3 tests\ntest a::b ... ok\ntest a::c ... FAILED\r\ntest d ... FAILED\n";
    assert_eq!(process::first_failure(output).as_deref(), Some("a::c"));
    assert_eq!(process::first_failure("test a ... ok\n"), None);
}

/// The start of the names of the two tests below, which misbehave only in
/// a test program started with an argument that starts with it.
const HELPER: &str = "mutate::tests::helper_for_the_runner_";

fn started_as_helper() -> bool {
    std::env::args().any(|argument| argument.starts_with(HELPER))
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_fails() {
    assert!(!started_as_helper(), "fails on purpose");
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_hangs() {
    if started_as_helper() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// This test program, run as a test program of the runner's.
fn this_program() -> TestProgram {
    TestProgram {
        path: std::env::current_exe().expect("this program"),
        folder: crate::root().join("xtask"),
    }
}

#[test]
fn a_run_stops_at_its_first_failing_test() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("bismuth-mutate-runner-{}", std::process::id())));
    std::fs::create_dir_all(&scratch.0).expect("made");
    let log = scratch.0.join("first-failure.log");
    let started = std::time::Instant::now();
    let arguments = ["--ignored".to_string(), HELPER.to_string()];
    let run = process::run(&[this_program()], &arguments, Duration::from_secs(50), &log);
    assert_eq!(
        run,
        Ok(process::Run::Failed(Some(format!("{HELPER}fails")))),
        "{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    // Without stopping at the failure it would wait for the test that
    // sleeps for 60 seconds.
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_run_past_its_limit_is_killed() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("bismuth-mutate-limit-{}", std::process::id())));
    std::fs::create_dir_all(&scratch.0).expect("made");
    let log = scratch.0.join("limit.log");
    let started = std::time::Instant::now();
    let arguments = [
        "--ignored".to_string(),
        "--exact".to_string(),
        format!("{HELPER}hangs"),
    ];
    let run = process::run(&[this_program()], &arguments, Duration::from_secs(1), &log);
    assert_eq!(run, Ok(process::Run::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    // The program was killed and waited for, so its log can go.
    std::fs::remove_file(&log).expect("no longer held open");
}
// The report.

fn a_mutation(line: usize, after: &str) -> Mutation {
    Mutation {
        file: "timers/src/rate.rs".into(),
        line,
        change: kinds::Change {
            kind: Kind::Compare,
            start: 0,
            end: 1,
            replacement: "<=".into(),
        },
        before: "a < b".into(),
        after: after.into(),
    }
}

#[test]
fn the_report_counts_and_lists_what_was_not_noticed() {
    let results = vec![
        (
            a_mutation(1, "a <= b"),
            Verdict::Noticed(Some("tests::x".into())),
        ),
        (a_mutation(2, "a <= b"), Verdict::NotNoticed),
        (a_mutation(3, "a <= b"), Verdict::DidNotBuild),
        (a_mutation(4, "a <= b"), Verdict::TimedOut),
        (a_mutation(5, ""), Verdict::NotNoticed),
        (a_mutation(6, "a <= b"), Verdict::Noticed(None)),
    ];
    assert_eq!(
        summary(&results),
        [
            "mutate: 6 mutations: 2 noticed, 2 NOT NOTICED, 1 did not build, 1 timed out",
            "",
            "Not noticed by any test:",
            "",
            "- `timers/src/rate.rs:2` compare: `a < b` -> `a <= b`",
            "- `timers/src/rate.rs:5` compare: `a < b` -> removed",
        ]
    );
    assert_eq!(
        summary(&results[..1]),
        [
            "mutate: 1 mutations: 1 noticed, 0 NOT NOTICED, 0 did not build, 0 timed out",
            "mutate: every mutation that built was noticed or timed out",
        ]
    );
    let words: Vec<String> = results.iter().map(|(_, verdict)| verdict.words()).collect();
    assert_eq!(
        words,
        [
            "noticed by tests::x",
            "NOT NOTICED",
            "did not build",
            "timed out",
            "NOT NOTICED",
            "noticed"
        ]
    );
}

#[test]
fn times_read_as_a_person_says_them() {
    assert_eq!(duration_text(Duration::from_millis(850)), "850 ms");
    assert_eq!(duration_text(Duration::from_millis(4250)), "4.2 s");
    assert_eq!(duration_text(Duration::from_secs(185)), "3 min 5 s");
    assert_eq!(duration_text(Duration::from_secs(3720)), "1 h 2 min");
}

// The copy.

/// A folder removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_copy_is_kept_apart_from_the_source() {
    let root = Path::new("/r");
    assert!(Mirror::new(root, Path::new("/r/target/mutate/repo")).is_ok());
    assert!(Mirror::new(Path::new("/r/a/data"), Path::new("/r/target/m")).is_ok());
    for copy in ["/r/mutate", "/", "/r", "/r/src/target"] {
        assert!(Mirror::new(root, Path::new(copy)).is_err(), "{copy}");
    }
}

#[test]
fn a_refresh_makes_the_copy_hold_exactly_the_files() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("bismuth-mutate-mirror-{}", std::process::id())));
    let source = scratch.0.join("source");
    let copy = scratch.0.join("target").join("copy");
    let write = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
        std::fs::write(path, text).expect("written");
    };
    write(&source.join("a.rs"), "a\r\n");
    write(&source.join("d/b.rs"), "b\n");
    let mirror = Mirror::new(&source, &copy).expect("apart");
    let files = vec!["a.rs".to_string(), "d/b.rs".to_string()];
    assert_eq!(mirror.refresh(&files).expect("refreshed").written, 2);
    // Bytes are kept as they are, line endings included.
    assert_eq!(std::fs::read(copy.join("a.rs")).expect("read"), b"a\r\n");
    // Its own build output and git folder stay; a stray file goes.
    write(&copy.join("target/debug/x"), "built");
    write(&copy.join(".git/HEAD"), "ref");
    write(&copy.join("d/stray.rs"), "left behind");
    write(&copy.join("a.rs"), "a mutation left behind");
    let refreshed = mirror.refresh(&files).expect("refreshed");
    assert_eq!(
        refreshed,
        mirror::Refreshed {
            written: 1,
            removed: 1
        }
    );
    assert_eq!(std::fs::read(copy.join("a.rs")).expect("read"), b"a\r\n");
    assert!(copy.join("target/debug/x").exists() && copy.join(".git/HEAD").exists());
    assert!(!copy.join("d/stray.rs").exists());
    // Unchanged files are not written again.
    assert_eq!(mirror.refresh(&files).expect("refreshed").written, 0);
    for outside in ["../a.rs", "target/x", ".git/config", "/abs.rs", ""] {
        assert!(mirror.write(outside, b"x").is_err(), "{outside}");
    }
}

// A run on the fixture crate.

/// The text of every source file under `folder`, for comparing before and
/// after a run.
fn snapshot(folder: &Path) -> Vec<(String, Vec<u8>)> {
    mirror::all_files(folder)
        .expect("lists")
        .into_iter()
        .map(|file| {
            let bytes = std::fs::read(folder.join(&file)).expect("reads");
            (file, bytes)
        })
        .collect()
}

#[test]
fn a_run_on_the_fixture_gives_the_known_verdicts() {
    let root = crate::root();
    let fixture = root.join("xtask/tests/data/mutate-fixture");
    let before = snapshot(&fixture);
    let text = std::fs::read_to_string(fixture.join("src/lib.rs")).expect("reads");
    let mutations = mutations_in("src/lib.rs", &text).expect("scans");
    let job = Job {
        mirror: Mirror::new(&fixture, &root.join("target").join("mutate-fixture")).expect("apart"),
        files: mirror::all_files(&fixture).expect("lists"),
        git: false,
        mutations: &mutations,
        tests: vec![],
        timeout: Some(Duration::from_secs(3)),
    };
    let mut said = Vec::new();
    let results = execute(&job, &mut |line| said.push(line.to_string())).expect("runs");
    let found: Vec<(String, Verdict)> = results
        .into_iter()
        .map(|(mutation, verdict)| (describe(&mutation), verdict))
        .collect();
    let noticed = |test: &str| Verdict::Noticed(Some(test.to_string()));
    assert_eq!(
        found,
        [
            (
                "src/lib.rs:6 int: `const N: usize = 2;` -> `const N: usize = 3;`".to_string(),
                Verdict::DidNotBuild
            ),
            (
                "src/lib.rs:6 int: `const N: usize = 2;` -> `const N: usize = 1;`".to_string(),
                Verdict::DidNotBuild
            ),
            (
                "src/lib.rs:10 compare: `a < b` -> `a <= b`".to_string(),
                noticed("tests::below_is_strict")
            ),
            (
                "src/lib.rs:16 compare: `if a > b { a } else { b }` -> `if a >= b { a } else { b }`"
                    .to_string(),
                Verdict::NotNoticed
            ),
            (
                "src/lib.rs:21 not: `while !ready {}` -> `while ready {}`".to_string(),
                Verdict::TimedOut
            ),
            (
                "src/lib.rs:26 int: `[0, 0]` -> `[1, 0]`".to_string(),
                noticed("tests::zeros_are_zero")
            ),
            (
                "src/lib.rs:26 int: `[0, 0]` -> `[0, 1]`".to_string(),
                noticed("tests::zeros_are_zero")
            ),
        ],
        "{}",
        said.join("\n")
    );
    assert_eq!(
        snapshot(&fixture),
        before,
        "the fixture itself is untouched"
    );
    // The copy holds the fixture as it was, not the last change.
    assert_eq!(
        std::fs::read_to_string(root.join("target/mutate-fixture/src/lib.rs")).expect("reads"),
        text
    );
}

#[test]
fn tests_that_fail_or_do_not_build_unchanged_stop_the_run() {
    let root = crate::root();
    let fixture = root.join("xtask/tests/data/mutate-fixture");
    let text = std::fs::read_to_string(fixture.join("src/lib.rs")).expect("reads");
    let mutations = mutations_in("src/lib.rs", &text).expect("scans");
    let run = |tests: &[&str]| {
        let job = Job {
            mirror: Mirror::new(
                &fixture,
                &root.join("target").join("mutate-fixture-baseline"),
            )
            .expect("apart"),
            files: mirror::all_files(&fixture).expect("lists"),
            git: false,
            mutations: &mutations,
            tests: tests.iter().map(|word| word.to_string()).collect(),
            timeout: None,
        };
        let mut said = Vec::new();
        let result = execute(&job, &mut |line| said.push(line.to_string()));
        (result, said)
    };
    // No such test program: the build fails.
    match run(&["--test", "no-such-test"]) {
        (Err(Stopped::Baseline(message)), _) => assert!(
            message.starts_with("the tests do not build with the code unchanged"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    // An option the test programs refuse: the run fails.
    match run(&["--", "--no-such-option"]) {
        (Err(Stopped::Baseline(message)), said) => {
            assert!(
                message.starts_with("the tests fail with the code unchanged"),
                "{message}"
            );
            assert!(
                !said.iter().any(|line| line.contains("[1/")),
                "nothing was mutated: {said:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}
