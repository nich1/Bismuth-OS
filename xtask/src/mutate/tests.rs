//! Tests of `cargo xtask mutate`: the scanner on the tricky cases, each kind
//! of change with its exact text, the sampling, the options, the report,
//! the copy, and a run on the fixture crate in `xtask/tests/data`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::kinds::{self, Kind, changes, nudged};
use super::lock::{self, Lock, Refused};
use super::mirror::{self, Mirror};
use super::process::{self, Mode, Run, TestProgram};
use super::scan::{Source, Tok, tokens};
use super::{
    CompiledIn, Job, Mutation, Options, Place, Stopped, Target, Verdict, describe, duration_text,
    execute, is_test_file, module_declarations, mutations_in, package_files, parse, plan_and_run,
    sample, summary, target, workspace_packages,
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
fn rust_whitespace_preserves_test_exclusions() {
    for space in "\u{85}\u{200e}\u{200f}\u{2028}\u{2029}\t\n\u{b}\u{c}\r ".chars() {
        for attribute in [
            format!("#[cfg({space}test)]"),
            format!("#[{space}cfg{space}(test{space})]"),
            format!("#[cfg(all{space}(unix, all({space}test{space})))]"),
            format!("#[{space}test{space}]"),
        ] {
            let text = format!(
                "{attribute} fn hidden() {{ assert!(true); }}\n\
                 fn café() -> bool {{ /* true /* false */ */ let _ = r#\"true\"#; false{space}}}"
            );
            let candidates = changes(&text).unwrap();
            assert_eq!(candidates.len(), 1, "{text:?}");
            let change = &candidates[0];
            assert_eq!(change.kind, Kind::Bool);
            assert_eq!(change.start, text.rfind("false").unwrap());
            assert_eq!(&text[change.start..change.end], "false");
            assert_eq!(change.replacement, "true");
        }
    }
}

#[test]
fn rust_whitespace_separates_tokens_without_splitting_names() {
    let text = "café\u{85}r#été\u{200e}'α\u{200f}123u8\u{2028}0x1\u{2029}1.\u{85}true";
    let parts: Vec<_> = tokens(text)
        .unwrap()
        .into_iter()
        .map(|token| (token.kind, &text[token.start..token.end]))
        .collect();
    assert_eq!(
        parts,
        [
            (Tok::Ident, "café"),
            (Tok::Ident, "r#été"),
            (Tok::Lifetime, "'α"),
            (Tok::Int, "123u8"),
            (Tok::Int, "0x1"),
            (Tok::Float, "1."),
            (Tok::Ident, "true"),
        ]
    );
    assert_eq!(tokens("1.max(2)").unwrap()[0].kind, Tok::Int);
    assert_eq!(tokens("r#\u{85}name").unwrap()[0].end, 1);
    assert_eq!(tokens("'α").unwrap()[0].end, "'α".len());
    // Non-breaking space is not Rust whitespace.
    assert!(!tokens("\u{a0}").unwrap().is_empty());
    assert_eq!(
        kinds_in("macro_rules!\u{85}m { () => { true } } fn live() -> bool { false }"),
        ["bool"]
    );
}

#[test]
fn a_cfg_that_requires_test_is_test_code() {
    // `test` alone, or among the conditions of `all`, at any depth of `all`.
    for attribute in [
        "#[cfg(test)]",
        "#[cfg(all(test, feature = \"x\"))]",
        "#[cfg(all(unix, all(test, debug_assertions)))]",
        "#[cfg(all(target_arch = \"x86_64\", test))]",
    ] {
        let text = format!("{attribute}\nfn t() -> bool {{ true }}\nfn f() -> u8 {{ 0 }}\n");
        assert_eq!(kinds_in(&text), ["int"], "{attribute}");
    }
    // Code that is also built outside the tests.
    for attribute in [
        "#[cfg(any(test, feature = \"x\"))]",
        "#[cfg(not(test))]",
        "#[cfg(all(not(test), unix))]",
        "#[cfg(feature = \"test\")]",
        "#[cfg(all())]",
        "#[inline]",
    ] {
        let text = format!("{attribute}\nfn t() -> bool {{ true }}\nfn f() -> u8 {{ 0 }}\n");
        assert_eq!(kinds_in(&text), ["bool", "int"], "{attribute}");
    }
}

#[test]
fn a_test_only_block_statement_hides_only_itself() {
    let text = "fn f() -> bool {\n    #[cfg(test)]\n    {\n        check(1);\n    }\n    \
                let a = 2;\n    a < 3\n}\n";
    assert_eq!(kinds_in(text), ["int", "int", "compare", "int", "int"]);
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
        "--stop-at-first-failure",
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
            mode: Mode::StopAtFirstFailure,
            ..Options::default()
        }
    );
    let lines = parse(&["--file", "a.rs", "--lines", "3-9"]).expect("read");
    assert_eq!(lines.lines, [(3, 9)]);
    // Tests run to their end unless asked otherwise.
    assert_eq!(lines.mode, Mode::ToTheEnd);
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
fn a_path_is_read_from_every_form_of_string() {
    for (literal, path) in [
        ("\"../../kernel/src/x.rs\"", Some("../../kernel/src/x.rs")),
        (
            "\"..\\\\..\\\\kernel\\\\src\\\\x.rs\"",
            Some("../../kernel/src/x.rs"),
        ),
        (
            "r\"..\\..\\kernel\\src\\x.rs\"",
            Some("../../kernel/src/x.rs"),
        ),
        ("r\"a/x.rs\"", Some("a/x.rs")),
        ("r#\"a/x.rs\"#", Some("a/x.rs")),
        ("r##\"a/\"#x.rs\"##", Some("a/\"#x.rs")),
        ("x", None),
        ("r#\"a\"", None),
    ] {
        assert_eq!(
            super::path_value(literal),
            path.map(str::to_string),
            "{literal}"
        );
    }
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
    let compiled_in = |file: &str, module: &str| {
        tested.contains(&CompiledIn {
            file: file.into(),
            module: module.into(),
            declared_in: "xtask/src/main.rs".into(),
        })
    };
    assert!(
        compiled_in("kernel/src/physical.rs", "kernel_physical"),
        "{tested:?}"
    );
    // Also when not under `#[cfg(test)]`, as for the boot test.
    assert!(
        compiled_in("kernel/src/screen.rs", "kernel_screen"),
        "{tested:?}"
    );
    // Which packages build on the development machine.
    assert!(find("xtask").host && find("bismuth-display").host);
    assert!(!find("bismuth-kernel").host && !find("bismuth-boot").host);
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

#[test]
fn a_file_xtask_compiles_in_is_tested_there_and_one_built_nowhere_is_refused() {
    // Read from the real `xtask/src/main.rs`.
    let root = crate::root();
    let visible = crate::map_rows::repository_files(&root).expect("lists");
    let choose = |file: &str, test: Option<&str>| {
        let options = Options {
            file: Some(root.join(file).display().to_string()),
            test: test.map(process::words),
            ..Options::default()
        };
        target(&root, &options, &visible).map(|target| target.tests.join(" "))
    };
    for (file, tests) in [
        ("kernel/src/found.rs", "--package xtask kernel_found"),
        ("kernel/src/physical.rs", "--package xtask kernel_physical"),
        // Compiled in outside `#[cfg(test)]` too, for the boot test.
        ("kernel/src/screen.rs", "--package xtask kernel_screen"),
        // Under a module name that is not `kernel_` and its file's name.
        ("boot/src/leave.rs", "--package xtask leave"),
        ("boot/src/report.rs", "--package xtask boot_report"),
        // A library keeps its package's own tests.
        ("display/src/console.rs", "--package bismuth-display"),
    ] {
        assert_eq!(choose(file, None), Ok(tests.to_string()), "{file}");
    }
    // Also with `--package xtask` given.
    let options = Options {
        package: Some("xtask".into()),
        file: Some(root.join("kernel/src/found.rs").display().to_string()),
        ..Options::default()
    };
    assert_eq!(
        target(&root, &options, &visible).map(|target| target.tests.join(" ")),
        Ok("--package xtask kernel_found".to_string())
    );
    // And says why.
    let why = |file: &str, test: Option<Vec<String>>| {
        let options = Options {
            file: Some(root.join(file).display().to_string()),
            test,
            ..Options::default()
        };
        target(&root, &options, &visible).map(|target| target.why)
    };
    assert_eq!(
        why("boot/src/leave.rs", None),
        Ok(
            "xtask compiles boot/src/leave.rs in as its module leave (a #[path] module in \
            xtask/src/main.rs), so its tests are that module's"
                .to_string()
        )
    );
    assert_eq!(
        why("display/src/console.rs", None),
        Ok(
            "display/src/console.rs is in bismuth-display, so its tests are the package's own"
                .to_string()
        )
    );
    assert_eq!(
        why(
            "display/src/console.rs",
            Some(vec!["--package".into(), "xtask".into()])
        ),
        Ok("given with --test".to_string())
    );
    // A kernel file no host test builds is refused, not run with tests that
    // cannot build it.
    let error = choose("kernel/src/storage.rs", None).expect_err("refused");
    assert!(
        error.contains("no host test builds this file")
            && error.contains("only the boot test (`cargo xtask test`) exercises it"),
        "{error}"
    );
    // An explicit `--test` still wins.
    assert_eq!(
        choose(
            "kernel/src/storage.rs",
            Some("--package xtask kernel_found")
        ),
        Ok("--package xtask kernel_found".to_string())
    );
    assert_eq!(
        choose("kernel/src/found.rs", Some("--package xtask")),
        Ok("--package xtask".to_string())
    );
}

/// A workspace of a kernel that does not build on the host and an `xtask`
/// that compiles some of its files in, each in a way of its own. Returns
/// the files git would see.
fn compiled_in_workspace(folder: &Path) -> Vec<String> {
    let mut visible = Vec::new();
    let mut write = |name: &str, text: &str| {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
        std::fs::write(path, text).expect("written");
        visible.push(name.to_string());
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"kernel\", \"xtask\"]\ndefault-members = [\"xtask\"]\n",
    );
    write(
        "kernel/Cargo.toml",
        "[package]\nname = \"bismuth-kernel\"\n",
    );
    let kernel = [
        "back", "rawback", "raw", "hashed", "deep", "two", "screen", "shared", "nowhere",
    ];
    let mut main = String::new();
    for name in kernel {
        main.push_str(&format!("mod {name};\n"));
        write(
            &format!("kernel/src/{name}.rs"),
            "pub fn f(a: u8) -> bool { a < 1 }\n",
        );
    }
    write("kernel/src/main.rs", &main);
    write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n");
    write(
        "xtask/src/main.rs",
        concat!(
            "#[cfg(test)]\nmod helpers;\n",
            "#[cfg(test)]\n#[path = \"..\\\\..\\\\kernel\\\\src\\\\back.rs\"]\nmod kernel_back;\n",
            "#[cfg(test)]\n#[path = r\"..\\..\\kernel\\src\\rawback.rs\"]\nmod kernel_rawback;\n",
            "#[cfg(test)]\n#[path = r\"../../kernel/src/raw.rs\"]\nmod kernel_raw;\n",
            "#[cfg(test)]\n#[path = r#\"../../kernel/src/hashed.rs\"#]\nmod kernel_hashed;\n",
            "#[cfg(test)]\n#[path = \"../../kernel/src/two.rs\"]\nmod kernel_two;\n",
            "#[cfg(test)]\n#[path = \"../../kernel/src/two.rs\"]\nmod two_again;\n",
            "#[path = \"../../kernel/src/screen.rs\"]\nmod kernel_screen;\n",
            // Built outside the tests twice: still one of xtask's files.
            "#[path = \"../../kernel/src/shared.rs\"]\nmod shared_one;\n",
            "#[path = \"../../kernel/src/shared.rs\"]\nmod shared_two;\n",
            "fn main() {}\n",
        ),
    );
    // Reached only through a test-only module.
    write(
        "xtask/src/helpers.rs",
        "#[path = \"../../kernel/src/deep.rs\"]\nmod kernel_deep;\n",
    );
    visible
}

/// The tests and the reason `target` gives for `file` in the workspace of
/// [`compiled_in_workspace`] made in a scratch folder `name`, with
/// `--package` if given.
fn choose_in_workspace(
    name: &str,
    package: Option<&str>,
    file: &str,
) -> std::result::Result<(String, String), String> {
    let scratch = Scratch(scratch_folder(name));
    let visible = compiled_in_workspace(&scratch.0);
    let options = Options {
        package: package.map(str::to_string),
        file: Some(scratch.0.join(file).display().to_string()),
        ..Options::default()
    };
    target(&scratch.0, &options, &visible).map(|target| (target.tests.join(" "), target.why))
}

#[test]
fn a_compiled_in_file_with_its_own_package_named_is_refused_naming_its_modules() {
    let error = choose_in_workspace("named-own", Some("bismuth-kernel"), "kernel/src/screen.rs")
        .expect_err("refused");
    assert_eq!(
        error,
        "kernel/src/screen.rs is built only for bismuth-kernel's own target, so no test of \
         bismuth-kernel builds it on the host; xtask compiles it in as its module \
         kernel_screen: leave out --package, or give --package xtask"
    );
    let error = choose_in_workspace("named-own-two", Some("bismuth-kernel"), "kernel/src/two.rs")
        .expect_err("refused");
    assert!(
        error.contains("as its modules kernel_two and two_again:"),
        "{error}"
    );
    // A file compiled in nowhere is still refused as such.
    let error =
        choose_in_workspace("named-nowhere", None, "kernel/src/nowhere.rs").expect_err("refused");
    assert!(error.contains("xtask compiles it in nowhere"), "{error}");
}

#[test]
fn a_file_compiled_in_twice_runs_every_modules_tests() {
    let (tests, why) = choose_in_workspace("twice", None, "kernel/src/two.rs").expect("chosen");
    assert_eq!(tests, "--package xtask -- kernel_two two_again");
    assert_eq!(
        why,
        "xtask compiles kernel/src/two.rs in as its modules kernel_two and two_again (#[path] \
         modules in xtask/src/main.rs), so its tests are those modules'"
    );
}

#[test]
fn path_modules_behind_test_modules_in_backslashes_and_raw_strings_are_found() {
    let scratch = Scratch(scratch_folder("compiled-in"));
    let root = scratch.0.clone();
    let visible = compiled_in_workspace(&root);
    let choose = |package: Option<&str>, file: &str| {
        let options = Options {
            package: package.map(str::to_string),
            file: Some(root.join(file).display().to_string()),
            ..Options::default()
        };
        target(&root, &options, &visible).map(|target| (target.tests.join(" "), target.why))
    };
    // A path with backslashes, a raw string, one reached only through a
    // `#[cfg(test)]` module.
    for (file, module) in [
        ("kernel/src/back.rs", "kernel_back"),
        ("kernel/src/rawback.rs", "kernel_rawback"),
        ("kernel/src/raw.rs", "kernel_raw"),
        ("kernel/src/hashed.rs", "kernel_hashed"),
        ("kernel/src/deep.rs", "kernel_deep"),
    ] {
        assert_eq!(
            choose(None, file).map(|(tests, _)| tests),
            Ok(format!("--package xtask {module}")),
            "{file}"
        );
    }
    let (_, why) = choose(None, "kernel/src/deep.rs").expect("chosen");
    assert!(
        why.contains("(a #[path] module in xtask/src/helpers.rs)"),
        "{why}"
    );
    // Which files are xtask's own does not change: not those under test.
    let packages = workspace_packages(&root).expect("reads");
    let xtask = packages.iter().find(|p| p.name == "xtask").expect("xtask");
    let (files, compiled) = package_files(&root, xtask).expect("lists");
    assert_eq!(
        files,
        [
            "kernel/src/screen.rs",
            "kernel/src/shared.rs",
            "xtask/src/main.rs"
        ]
    );
    assert_eq!(compiled.len(), 10, "{compiled:?}");
}

#[test]
fn a_file_reached_through_test_code_first_is_still_the_packages_own() {
    let scratch = Scratch(scratch_folder("test-code-first"));
    let root = scratch.0.clone();
    compiled_in_workspace(&root);
    // `screen.rs` declared outside the tests after a test-only module that
    // declares it too: the files are read last declared first, so it is
    // reached through the test-only module before it is reached as one of
    // xtask's own, and must be listed all the same.
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).expect("written");
    write(
        "xtask/src/main.rs",
        concat!(
            "#[path = \"../../kernel/src/screen.rs\"]\nmod kernel_screen;\n",
            "#[cfg(test)]\nmod helpers;\n",
            "fn main() {}\n",
        ),
    );
    write(
        "xtask/src/helpers.rs",
        "#[path = \"../../kernel/src/screen.rs\"]\nmod screen_under_test;\n",
    );
    let packages = workspace_packages(&root).expect("reads");
    let xtask = packages.iter().find(|p| p.name == "xtask").expect("xtask");
    let (files, compiled) = package_files(&root, xtask).expect("lists");
    assert_eq!(files, ["kernel/src/screen.rs", "xtask/src/main.rs"]);
    assert_eq!(
        compiled
            .iter()
            .map(|c| (c.module.as_str(), c.declared_in.as_str()))
            .collect::<Vec<_>>(),
        [
            ("kernel_screen", "xtask/src/main.rs"),
            ("screen_under_test", "xtask/src/helpers.rs")
        ]
    );
}

#[test]
fn several_line_ranges_are_accepted() {
    let ranges = |args: &[&str]| {
        let mut all = vec!["--file", "a.rs"];
        all.extend(args);
        parse(&all).map(|options| options.lines)
    };
    // One, several, the flag repeated (and sorted).
    assert_eq!(ranges(&["--lines", "3-9"]), Ok(vec![(3, 9)]));
    assert_eq!(ranges(&["--lines", "7-7"]), Ok(vec![(7, 7)]));
    assert_eq!(
        ranges(&["--lines", "300-345,500-560"]),
        Ok(vec![(300, 345), (500, 560)])
    );
    assert_eq!(
        ranges(&["--lines", "500-560", "--lines", "300-345"]),
        Ok(vec![(300, 345), (500, 560)])
    );
    // Overlapping, inside one another, adjacent, the same twice: merged.
    assert_eq!(ranges(&["--lines", "1-10,5-20"]), Ok(vec![(1, 20)]));
    assert_eq!(ranges(&["--lines", "1-30,5-20"]), Ok(vec![(1, 30)]));
    assert_eq!(ranges(&["--lines", "11-20,1-10"]), Ok(vec![(1, 20)]));
    assert_eq!(
        ranges(&["--lines", "3-9", "--lines", "3-9"]),
        Ok(vec![(3, 9)])
    );
    // A gap of one line keeps them apart.
    assert_eq!(
        ranges(&["--lines", "1-10,12-20"]),
        Ok(vec![(1, 10), (12, 20)])
    );
    // None given: the whole file.
    assert_eq!(ranges(&[]), Ok(vec![]));
    // Reversed, from line 0, malformed.
    for (value, message) in [
        (
            "5-2",
            "--lines 5-2: give a first line from 1 up to the last",
        ),
        (
            "1-3,9-4",
            "--lines 9-4: give a first line from 1 up to the last",
        ),
        (
            "0-3",
            "--lines 0-3: give a first line from 1 up to the last",
        ),
    ] {
        assert_eq!(
            ranges(&["--lines", value]),
            Err(message.to_string()),
            "{value}"
        );
    }
    for (value, part) in [
        ("5", "5"),
        ("a-b", "a-b"),
        ("3-", "3-"),
        ("-4", "-4"),
        ("3-9,", ""),
        ("3-9;10-12", "3-9;10-12"),
        ("1-2-3", "1-2-3"),
    ] {
        assert_eq!(
            ranges(&["--lines", value]),
            Err(format!(
                "--lines takes <a>-<b>, or several separated by commas, not {part:?}"
            )),
            "{value}"
        );
    }
}

#[test]
fn a_line_range_past_the_end_of_the_file_is_refused() {
    let root = crate::root();
    let visible = crate::map_rows::repository_files(&root).expect("lists");
    let choose = |lines: Vec<(usize, usize)>| {
        let options = Options {
            file: Some(root.join("timers/src/rate.rs").display().to_string()),
            lines,
            ..Options::default()
        };
        target(&root, &options, &visible).map(|_| ())
    };
    let rate = std::fs::read_to_string(root.join("timers/src/rate.rs"))
        .expect("reads")
        .lines()
        .count();
    assert_eq!(choose(vec![(1, 2), (rate, rate)]), Ok(()));
    assert_eq!(
        choose(vec![(1, 2), (rate, rate + 1)]),
        Err(format!(
            "--lines {rate}-{} goes past the end of timers/src/rate.rs, which has {rate} lines",
            rate + 1
        ))
    );
}

#[test]
fn the_tests_and_the_lines_left_out_are_said_first() {
    // The fixture's mutations are on lines 6, 6, 10, 16, 21, 26 and 26.
    let fixture = crate::root().join("xtask/tests/data/mutate-fixture");
    let target = Target {
        files: vec!["src/lib.rs".into()],
        tests: vec!["--package".into(), "fixture".into()],
        why: "the reason".into(),
    };
    let (_scratch, place) = copy_place("mutate-list-lines");
    let list = |lines: Vec<(usize, usize)>| {
        let options = Options {
            list: true,
            lines,
            ..Options::default()
        };
        let visible = mirror::all_files(&fixture).expect("lists");
        let mut said = Vec::new();
        plan_and_run(&fixture, &options, &target, visible, &place, &mut |line| {
            said.push(line.to_string())
        })
        .expect("lists");
        said
    };
    assert_eq!(
        list(vec![(9, 11), (20, 22)]),
        [
            "mutate: tests: `cargo test --package fixture`: the reason",
            "mutate: 2 mutations in src/lib.rs (1 file)",
            "mutate: --lines 9-11,20-22: 5 more mutations of the file lie outside these lines \
             and are left out, so the run is partial",
            "[1] src/lib.rs:10 compare: `a < b` -> `a <= b`",
            "[2] src/lib.rs:21 not: `while !ready {}` -> `while ready {}`",
        ]
    );
    assert_eq!(
        list(vec![(1, 9), (11, 30)])[2],
        "mutate: --lines 1-9,11-30: 1 more mutation of the file lies outside these lines and is \
         left out, so the run is partial"
    );
    assert_eq!(
        list(vec![(1, 30)])[2],
        "mutate: --lines 1-30: no other mutation of the file lies outside these lines"
    );
    // With --only, it counts only those kinds, and says so.
    let options = Options {
        list: true,
        lines: vec![(1, 12)],
        only: vec![Kind::Compare],
        ..Options::default()
    };
    let mut said = Vec::new();
    let visible = mirror::all_files(&fixture).expect("lists");
    plan_and_run(&fixture, &options, &target, visible, &place, &mut |line| {
        said.push(line.to_string())
    })
    .expect("lists");
    assert_eq!(
        said[2],
        "mutate: --lines 1-12: 1 more mutation of the file of the kinds --only names lies \
         outside these lines and is left out, so the run is partial"
    );
    // Without --lines there is no such line.
    let said = list(vec![]);
    assert_eq!(
        said[0],
        "mutate: tests: `cargo test --package fixture`: the reason"
    );
    assert!(said[1].starts_with("mutate: 7 mutations"), "{said:?}");
    assert!(said[2].starts_with("[1] "), "{said:?}");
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

/// The start of the names of the helper tests below, which misbehave only
/// in a test program started with an argument that starts with it.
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
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_lies() {
    if started_as_helper() {
        // Past libtest's capture of `println!`, as a test's own output can
        // be.
        use std::io::Write;
        let _ = std::io::stdout().write_all(b"test fake ... FAILED\n");
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_state_cleans_up() {
    if started_as_helper() {
        std::fs::write("state", "left behind").expect("written");
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::remove_file("state").expect("removed");
    }
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_state_fails() {
    if started_as_helper() {
        std::thread::sleep(Duration::from_millis(300));
        panic!("fails on purpose");
    }
}

#[test]
#[ignore = "run by the runner's tests below"]
fn helper_for_the_runner_spawns() {
    if started_as_helper() {
        let mut child = std::process::Command::new(std::env::current_exe().expect("this program"))
            .args(["--ignored", "--exact", &format!("{HELPER}hangs")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("started");
        std::fs::write("child.pid", child.id().to_string()).expect("written");
        std::thread::sleep(Duration::from_secs(30));
        // Never reached when the runner kills this helper on time.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Processes a test started, stopped with what they started if the test
/// fails, so that a failing test (as under a mutation of the code that
/// should stop them) leaves nothing running to hold this program's file.
struct StopOnFailure(Vec<u32>);

impl Drop for StopOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for pid in &self.0 {
                process::stop_tree(*pid);
            }
        }
    }
}

/// What a run of helpers gave: the verdict, the process ids of each test
/// program run, and the log.
struct HelperRun {
    run: crate::Result<Run>,
    pids: Vec<u32>,
    log: String,
}

/// Runs this test program with the helpers `names` (each after
/// [`HELPER`]) in `folder`.
fn run_helpers(folder: &Path, names: &[&str], limit: Duration, mode: Mode) -> HelperRun {
    let program = TestProgram {
        path: std::env::current_exe().expect("this program"),
        folder: folder.to_path_buf(),
    };
    let mut arguments = vec!["--ignored".to_string(), "--exact".to_string()];
    arguments.extend(names.iter().map(|name| format!("{HELPER}{name}")));
    let log = folder.join("run.log");
    let mut pids = Vec::new();
    let run = process::run(&[program], &arguments, limit, &log, mode, &mut |running| {
        if let Some((pid, _)) = running {
            pids.push(pid);
        }
    });
    HelperRun {
        run,
        pids,
        log: std::fs::read_to_string(&log).unwrap_or_default(),
    }
}

#[test]
fn a_failure_line_from_a_passing_test_is_not_a_failure() {
    let scratch = Scratch(scratch_folder("lies"));
    for mode in [Mode::ToTheEnd, Mode::StopAtFirstFailure] {
        let done = run_helpers(&scratch.0, &["lies"], Duration::from_secs(50), mode);
        assert_eq!(done.run, Ok(Run::Passed), "{mode:?}: {}", done.log);
    }
    // On the fast path, the fake line stops the program, the test it names
    // is not found alone, and the whole program then runs to its end, where
    // a real failure after the fake line counts.
    let done = run_helpers(
        &scratch.0,
        &["lies", "state_fails"],
        Duration::from_secs(50),
        Mode::StopAtFirstFailure,
    );
    assert!(
        matches!(done.run, Ok(Run::Failed(_))),
        "{:?}: {}",
        done.run,
        done.log
    );
    assert_eq!(done.pids.len(), 3, "{:?}", done.pids);
}

#[test]
fn a_failing_test_does_not_cut_the_others_short() {
    let scratch = Scratch(scratch_folder("state"));
    let done = run_helpers(
        &scratch.0,
        &["state_cleans_up", "state_fails"],
        Duration::from_secs(50),
        Mode::ToTheEnd,
    );
    assert_eq!(
        done.run,
        Ok(Run::Failed(Some(format!("{HELPER}state_fails")))),
        "{}",
        done.log
    );
    assert!(
        !scratch.0.join("state").exists(),
        "the other test was stopped before it cleaned up"
    );
}

#[test]
fn the_fast_path_stops_at_the_first_failure_and_confirms_it_alone() {
    let scratch = Scratch(scratch_folder("fast"));
    let started = std::time::Instant::now();
    let done = run_helpers(
        &scratch.0,
        &["fails", "hangs"],
        Duration::from_secs(50),
        Mode::StopAtFirstFailure,
    );
    assert_eq!(
        done.run,
        Ok(Run::FailedAlone(format!("{HELPER}fails"))),
        "{}",
        done.log
    );
    // The program, then the test alone; the one that hangs never waited for.
    assert_eq!(done.pids.len(), 2, "{:?}", done.pids);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        process::alone_arguments(
            &[
                "--ignored".into(),
                "filter".into(),
                "--skip".into(),
                "slow".into(),
                "--test-threads=1".into()
            ],
            "a::b"
        ),
        [
            "--ignored",
            "--skip",
            "slow",
            "--test-threads=1",
            "--exact",
            "a::b"
        ]
    );
}

#[test]
fn a_run_past_its_limit_is_killed_with_what_it_started() {
    let scratch = Scratch(scratch_folder("limit"));
    let started = std::time::Instant::now();
    let done = run_helpers(
        &scratch.0,
        &["spawns"],
        Duration::from_secs(3),
        Mode::ToTheEnd,
    );
    let mut stops = StopOnFailure(done.pids.clone());
    if let Some(child) = std::fs::read_to_string(scratch.0.join("child.pid"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
    {
        stops.0.push(child);
    }
    assert_eq!(done.run, Ok(Run::TimedOut), "{}", done.log);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stops.0.len(), 2, "the helper started its child");
    for pid in stops.0.clone() {
        // A process killed may take a moment to be gone.
        let mut still = process::running(pid);
        for _ in 0..50 {
            if still != Ok(None) {
                std::thread::sleep(Duration::from_millis(100));
                still = process::running(pid);
            }
        }
        assert_eq!(still, Ok(None), "process {pid} still runs");
    }
    // The program was killed and waited for, so its log can go.
    std::fs::remove_file(scratch.0.join("run.log")).expect("no longer held open");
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
    let error = "error[E0308]: mismatched types";
    let results = vec![
        (
            a_mutation(1, "a <= b"),
            Verdict::Noticed(Some("tests::x".into())),
        ),
        (a_mutation(2, "a <= b"), Verdict::NotNoticed),
        (a_mutation(3, "a <= b"), Verdict::DidNotBuild(error.into())),
        (a_mutation(4, "a <= b"), Verdict::TimedOut),
        (a_mutation(5, ""), Verdict::NotNoticed),
        (a_mutation(6, "a <= b"), Verdict::Noticed(None)),
        (
            a_mutation(7, "a <= b"),
            Verdict::NoticedAlone("tests::y".into()),
        ),
    ];
    assert_eq!(
        summary(&results),
        [
            "mutate: 7 mutations: 3 noticed, 2 NOT NOTICED, 1 timed out, 1 did not build (not \
             tested)",
            "mutate: 1 of the 7 mutations did not build, so no test ran on them; their lines \
             above give the first error",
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
            "mutate: 1 mutations: 1 noticed, 0 NOT NOTICED, 0 timed out, 0 did not build (not \
             tested)",
            "mutate: every mutation was noticed or timed out",
        ]
    );
    // Changes that did not build never read as a clean run.
    let unbuilt = [
        results[0].clone(),
        (a_mutation(3, "a <= b"), Verdict::DidNotBuild(error.into())),
    ];
    assert_eq!(
        summary(&unbuilt),
        [
            "mutate: 2 mutations: 1 noticed, 0 NOT NOTICED, 0 timed out, 1 did not build (not \
             tested)",
            "mutate: 1 of the 2 mutations did not build, so no test ran on them; their lines \
             above give the first error",
            "mutate: every mutation that was tested was noticed or timed out",
        ]
    );
    let words: Vec<String> = results.iter().map(|(_, verdict)| verdict.words()).collect();
    assert_eq!(
        words,
        [
            "noticed by tests::x",
            "NOT NOTICED",
            "did not build: error[E0308]: mismatched types",
            "timed out",
            "NOT NOTICED",
            "noticed",
            "noticed by tests::y (fast path: stopped there, then failed alone)",
        ]
    );
}

#[test]
fn a_build_failure_is_read_from_its_first_error() {
    let output = "   Compiling a v0.0.0\nwarning: unused\nerror[E0308]: mismatched types\n \
                  --> src/lib.rs:6:18\nerror: could not compile `a`\n";
    let failure = process::build_failure(output);
    assert_eq!(failure.first_error, "error[E0308]: mismatched types");
    assert_eq!(
        failure.head,
        "error[E0308]: mismatched types\n --> src/lib.rs:6:18\nerror: could not compile `a`"
    );
    // With no line starting `error`, the last line.
    assert_eq!(process::build_failure("a\nkilled\n").first_error, "killed");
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

/// A new empty folder for one test, apart from every other test run's.
fn scratch_folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("bismuth-mutate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).expect("made");
    folder
}

/// Makes `link` a link to the folder `to`, as the platform allows without
/// special rights: a junction on Windows, a symbolic link elsewhere.
/// `false` if it could not.
fn make_link(link: &Path, to: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(to)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(to, link).is_ok()
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (link, to);
        false
    }
}

#[test]
fn a_link_on_the_way_to_the_copy_is_refused() {
    // A link as the copy itself, and as a folder above it.
    for linked in [&["mutate", "repo"][..], &["mutate"][..]] {
        let scratch = Scratch(scratch_folder(&format!("link-{}", linked.len())));
        let source = scratch.0.join("source");
        let target = source.join("target");
        std::fs::create_dir_all(&target).expect("made");
        std::fs::write(source.join("a.rs"), "kept").expect("written");
        std::fs::write(source.join("ignored.txt"), "kept").expect("written");
        let mut link = target.clone();
        for part in &linked[..linked.len() - 1] {
            link.push(part);
            std::fs::create_dir_all(&link).expect("made");
        }
        link.push(linked[linked.len() - 1]);
        if !make_link(&link, &source) {
            eprintln!("skipped: this platform made no link without special rights");
            return;
        }
        let copy = target.join("mutate").join("repo");
        let refused = Mirror::new(&source, &target, &copy).map(|mirror| {
            let _ = mirror.refresh(&["a.rs".to_string()]);
            let _ = mirror.write("a.rs", b"a mutation");
        });
        let error = refused.expect_err("a copy through a link was accepted");
        assert!(error.contains("is a link"), "{error}");
        assert_eq!(std::fs::read(source.join("a.rs")).expect("read"), b"kept");
        assert!(source.join("ignored.txt").exists(), "a refresh removed it");
    }
}

#[test]
fn a_link_inside_the_copy_is_not_followed() {
    let scratch = Scratch(scratch_folder("inner-link"));
    let source = scratch.0.join("source");
    std::fs::create_dir_all(source.join("d")).expect("made");
    std::fs::write(source.join("d").join("b.rs"), "kept").expect("written");
    std::fs::write(source.join("d").join("ignored.rs"), "kept").expect("written");
    let target = scratch.0.join("target");
    let copy = target.join("copy");
    let mirror = Mirror::new(&source, &target, &copy).expect("apart");
    if !make_link(&copy.join("d"), &source.join("d")) || !make_link(&copy.join("target"), &source) {
        eprintln!("skipped: this platform made no link without special rights");
        return;
    }
    for error in [
        mirror.write("d/b.rs", b"a mutation").map(|_| ()),
        mirror.refresh(&["d/b.rs".to_string()]).map(|_| ()),
        mirror.own_folder("target", true).map(|_| ()),
    ] {
        let error = error.expect_err("written through a link");
        assert!(error.contains("is a link"), "{error}");
    }
    assert_eq!(
        std::fs::read(source.join("d").join("b.rs")).expect("read"),
        b"kept"
    );
    assert!(source.join("d").join("ignored.rs").exists(), "removed");
    // A link among the files a refresh would remove, not those it writes.
    std::fs::create_dir_all(source.join("e")).expect("made");
    std::fs::write(source.join("e").join("x.rs"), "kept").expect("written");
    std::fs::write(source.join("a.rs"), "a").expect("written");
    for name in ["d", "target"] {
        let link = copy.join(name);
        std::fs::remove_dir(&link)
            .or_else(|_| std::fs::remove_file(&link))
            .expect("link removed");
    }
    if !make_link(&copy.join("e"), &source.join("e")) {
        return;
    }
    let error = mirror
        .refresh(&["a.rs".to_string()])
        .expect_err("removed through a link");
    assert!(error.contains("is a link"), "{error}");
    assert!(source.join("e").join("x.rs").exists(), "removed");
    // Only the copy's own folders are its own.
    assert!(mirror.own_folder("src", true).is_err());
}

#[test]
fn the_copy_is_placed_by_its_real_path() {
    let (root, target) = (Path::new("/r"), Path::new("/r/target"));
    assert!(mirror::placement(root, target, Path::new("/r/target/mutate/repo")).is_ok());
    // The fixture: a source inside the repository, the copy in its target.
    assert!(mirror::placement(Path::new("/r/a/data"), target, Path::new("/r/target/m")).is_ok());
    // A `target` that is a link elsewhere is followed to where it leads.
    assert!(mirror::placement(root, Path::new("/elsewhere"), Path::new("/elsewhere/m")).is_ok());
    for (target, copy) in [
        ("/r/target", "/r/target"),
        ("/r/target", "/r/mutate"),
        ("/r/target", "/r"),
        ("/", "/"),
        ("/r", "/r/src/m"),
        // `target` a link into the tracked files.
        ("/r/src", "/r/src/mutate/repo"),
    ] {
        assert!(
            mirror::placement(root, Path::new(target), Path::new(copy)).is_err(),
            "{target} {copy}"
        );
    }
    // A copy in `target` that holds a source kept there.
    assert!(mirror::placement(Path::new("/t/m/src"), Path::new("/t"), Path::new("/t/m")).is_err());
    let scratch = Scratch(scratch_folder("placement"));
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).expect("made");
    let target = scratch.0.join("target");
    for copy in [
        target.join("a").join("..").join("..").join("source"),
        scratch.0.join("other"),
    ] {
        assert!(
            Mirror::new(&source, &target, &copy).is_err(),
            "{}",
            copy.display()
        );
    }
    // `..` in the target folder too, though it leads somewhere allowed.
    let roundabout = scratch.0.join("a").join("..").join("target");
    assert!(Mirror::new(&source, &roundabout, &roundabout.join("copy")).is_err());
}

#[test]
fn a_refresh_makes_the_copy_hold_exactly_the_files() {
    let scratch = Scratch(scratch_folder("mirror"));
    let source = scratch.0.join("source");
    let copy = scratch.0.join("target").join("copy");
    let write = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
        std::fs::write(path, text).expect("written");
    };
    write(&source.join("a.rs"), "a\r\n");
    write(&source.join("d/b.rs"), "b\n");
    let mirror = Mirror::new(&source, &scratch.0.join("target"), &copy).expect("apart");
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
    for outside in [
        "../a.rs",
        "d/../../a.rs",
        "target/x",
        ".git/config",
        "/abs.rs",
        "",
    ] {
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

/// A folder under the repository's `target` for one test run's copy, apart
/// from every other test run's, removed at the end.
fn copy_place(name: &str) -> (Scratch, Place) {
    let target = crate::root().join("target");
    let folder = target.join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let place = Place {
        target,
        copy: folder.join("repo"),
        git: false,
    };
    (Scratch(folder), place)
}

#[test]
fn the_fixture_runs_end_to_end() {
    let fixture = crate::root().join("xtask/tests/data/mutate-fixture");
    let before = snapshot(&fixture);
    let text = std::fs::read_to_string(fixture.join("src/lib.rs")).expect("reads");
    let (scratch, place) = copy_place("mutate-fixture");
    let options = Options {
        timeout: Some(Duration::from_secs(3)),
        ..Options::default()
    };
    let target = Target {
        files: vec!["src/lib.rs".into()],
        tests: vec![],
        why: String::new(),
    };
    let visible = mirror::all_files(&fixture).expect("lists");
    let mut said = Vec::new();
    let results = plan_and_run(&fixture, &options, &target, visible, &place, &mut |line| {
        said.push(line.to_string())
    })
    .expect("runs");
    let found: Vec<(String, Verdict)> = results
        .into_iter()
        .map(|(mutation, verdict)| (describe(&mutation), verdict))
        .collect();
    let noticed = |test: &str| Verdict::Noticed(Some(test.to_string()));
    let unbuilt = |found: &Verdict| matches!(found, Verdict::DidNotBuild(error) if error.starts_with("error"));
    assert!(
        found.len() == 7 && unbuilt(&found[0].1) && unbuilt(&found[1].1),
        "{found:?}"
    );
    assert_eq!(
        found[..2]
            .iter()
            .map(|(what, _)| what.as_str())
            .collect::<Vec<_>>(),
        [
            "src/lib.rs:6 int: `const N: usize = 2;` -> `const N: usize = 3;`",
            "src/lib.rs:6 int: `const N: usize = 2;` -> `const N: usize = 1;`",
        ]
    );
    assert_eq!(
        found[2..],
        [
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
    assert!(
        said.iter()
            .any(|line| line.contains("2 did not build (not tested)")),
        "{said:?}"
    );
    assert_eq!(
        snapshot(&fixture),
        before,
        "the fixture itself is untouched"
    );
    // The copy holds the fixture as it was, not the last change, and the
    // lock is gone.
    assert_eq!(
        std::fs::read_to_string(place.copy.join("src/lib.rs")).expect("reads"),
        text
    );
    assert!(!scratch.0.join("lock").exists());

    // Then in the same copy, already built: tests that fail or do not build
    // unchanged stop the run before any change.
    let mutations = mutations_in("src/lib.rs", &text).expect("scans");
    let run = |tests: &[&str]| {
        let job = Job {
            mirror: Mirror::new(&fixture, &place.target, &place.copy).expect("apart"),
            files: mirror::all_files(&fixture).expect("lists"),
            git: false,
            mutations: &mutations,
            tests: tests.iter().map(|word| word.to_string()).collect(),
            timeout: None,
            mode: Mode::ToTheEnd,
            lock: None,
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

/// A crate in `folder` whose build script fails from its third build on:
/// it builds unchanged twice, as a run does before its first change, then
/// never again.
fn breaking_crate(folder: &Path) {
    let write = |name: &str, text: &str| {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
        std::fs::write(path, text).expect("written");
    };
    write(
        "Cargo.toml",
        "[package]\nname = \"breaking\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         publish = false\n\n[workspace]\n",
    );
    write(
        "build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=src/lib.rs\");\n    \
         let count = std::path::Path::new(&std::env::var(\"OUT_DIR\").unwrap()).join(\"count\");\n    \
         let n: u32 = std::fs::read_to_string(&count).ok().and_then(|t| t.parse().ok()).unwrap_or(0);\n    \
         std::fs::write(&count, (n + 1).to_string()).unwrap();\n    \
         if n >= 2 {\n        panic!(\"fails from the third build on\");\n    }\n}\n",
    );
    write(
        "src/lib.rs",
        "pub fn below(a: u32) -> bool {\n    a < 7\n}\n\n#[cfg(test)]\nmod tests {\n    \
         #[test]\n    fn seven() {\n        assert!(!super::below(7));\n    }\n}\n",
    );
}

#[test]
fn a_copy_that_stops_building_unchanged_stops_the_run() {
    let scratch = Scratch(scratch_folder("broken"));
    let source = scratch.0.join("source");
    breaking_crate(&source);
    let text = std::fs::read_to_string(source.join("src/lib.rs")).expect("reads");
    let mutations = mutations_in("src/lib.rs", &text).expect("scans");
    assert_eq!(mutations.len(), 3);
    let target = scratch.0.join("target");
    let job = Job {
        mirror: Mirror::new(&source, &target, &target.join("copy")).expect("apart"),
        files: mirror::all_files(&source).expect("lists"),
        git: false,
        mutations: &mutations,
        tests: vec![],
        timeout: Some(Duration::from_secs(20)),
        mode: Mode::ToTheEnd,
        lock: None,
    };
    let mut said = Vec::new();
    let result = execute(&job, &mut |line| said.push(line.to_string()));
    match result {
        Err(Stopped::Broken(message)) => {
            assert!(
                message.starts_with(
                    "the copy no longer builds with the code unchanged, after 2 of 3 mutations"
                ) && message.contains("fails from the third build on"),
                "{message}"
            );
        }
        other => panic!("{other:?}\n{}", said.join("\n")),
    }
    // Each change that did not build says why.
    assert!(
        said.iter()
            .filter(|line| line.contains("did not build: error: failed to run custom build command"))
            .count()
            == 2,
        "{}",
        said.join("\n")
    );
}

// The lock.

/// A short-lived child. After waiting, the caller keeps it alive so its
/// Windows process handle prevents PID reuse during the lookup.
fn short_lived_child() -> std::process::Child {
    std::process::Command::new(std::env::current_exe().expect("this program"))
        .args(["--exact", "no-such-test"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("started")
}

/// This test program's file name.
fn this_file_name() -> String {
    std::env::current_exe()
        .expect("this program")
        .file_name()
        .expect("a name")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn a_second_run_is_refused_while_the_first_holds_the_lock() {
    let scratch = Scratch(scratch_folder("lock-held"));
    let path = scratch.0.join("lock");
    let mut said = Vec::new();
    let held = Lock::take(&path, &mut |line| said.push(line.to_string())).expect("taken");
    let text = std::fs::read_to_string(&path).expect("written");
    let holder = lock::read(&text).expect("read");
    assert_eq!(holder.run.pid, std::process::id());
    match Lock::take(&path, &mut |line| said.push(line.to_string())) {
        Err(Refused::Held(message)) => {
            assert!(message.starts_with("another run, process "), "{message}");
            // It started a moment ago.
            let ago: u64 = message
                .split("started ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .and_then(|seconds| seconds.parse().ok())
                .expect("its age");
            assert!(ago < 60, "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(said.is_empty(), "{said:?}");
    // The whole command stops the same way, before it builds anything.
    let (_folder, place) = copy_place("mutate-lock");
    let lock_path = place.copy.parent().expect("a folder").join("lock");
    std::fs::create_dir_all(lock_path.parent().expect("a folder")).expect("made");
    let _first = Lock::take(&lock_path, &mut |_| {}).expect("taken");
    let fixture = crate::root().join("xtask/tests/data/mutate-fixture");
    let target = Target {
        files: vec!["src/lib.rs".into()],
        tests: vec![],
        why: String::new(),
    };
    let visible = mirror::all_files(&fixture).expect("lists");
    let result = plan_and_run(
        &fixture,
        &Options::default(),
        &target,
        visible,
        &place,
        &mut |_| {},
    );
    assert!(matches!(result, Err(Stopped::Held(_))), "{result:?}");
    // Dropped, it is removed.
    drop(held);
    assert!(!path.exists());
}

#[test]
fn a_lock_left_by_a_killed_run_is_taken_over_and_its_test_program_stopped() {
    let scratch = Scratch(scratch_folder("lock-stale"));
    let path = scratch.0.join("lock");
    // The test program it left running, with a process of its own.
    let mut left = std::process::Command::new(std::env::current_exe().expect("this program"))
        .args(["--ignored", "--exact", &format!("{HELPER}spawns")])
        .current_dir(&scratch.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("started");
    let mut stops = StopOnFailure(vec![left.id()]);
    let child_pid = scratch.0.join("child.pid");
    let mut child = None;
    for _ in 0..100 {
        child = std::fs::read_to_string(&child_pid)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if child.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let child = child.expect("the helper started its child");
    stops.0.push(child);
    let mut ended = short_lived_child();
    ended.wait().expect("ended");
    let dead = ended.id();
    std::fs::write(
        &path,
        format!(
            "run {dead} xtask.exe\nstarted 0\ntest {} {}\n",
            left.id(),
            this_file_name()
        ),
    )
    .expect("written");
    let mut said = Vec::new();
    let taken = Lock::take(&path, &mut |line| said.push(line.to_string())).expect("taken over");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].contains(&format!(
            "left by process {dead}, which is no longer running"
        )),
        "{said:?}"
    );
    assert!(
        said[1].contains(&format!("process {}", left.id())) && said[1].contains("stopping it"),
        "{said:?}"
    );
    let mut gone = false;
    for _ in 0..100 {
        if left.try_wait().expect("waits").is_some() && process::running(child) == Ok(None) {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone, "the test program or its child still runs");
    // It is ours now.
    let holder = lock::read(&std::fs::read_to_string(&path).expect("read")).expect("read");
    assert_eq!(holder.run.pid, std::process::id());
    taken.test_program(Some((7, Path::new("/t/bismuth_timers-0a1b.exe"))));
    assert_eq!(
        lock::read(&std::fs::read_to_string(&path).expect("read"))
            .expect("read")
            .test,
        Some(lock::Named {
            pid: 7,
            program: "bismuth_timers-0a1b.exe".into()
        })
    );
    // A lock that names no run is not taken over.
    drop(taken);
    std::fs::write(&path, "").expect("written");
    assert!(matches!(
        Lock::take(&path, &mut |_| {}),
        Err(Refused::Held(_))
    ));
}

#[test]
fn a_running_program_is_matched_by_its_name() {
    assert!(process::same_program("xtask.exe", "xtask.exe"));
    assert!(process::same_program("xtask", "XTASK.EXE"));
    assert!(process::same_program(
        "bismuth_timers-0a1b2c3d",
        "bismuth_timers-"
    ));
    assert!(process::same_program("anything", ""));
    assert!(!process::same_program("xtask.exe", "notepad.exe"));
    assert!(!process::same_program("xtask-long-name", "xtask"));
    // Shorter than the 15 bytes Linux keeps: the whole name, so not a match.
    assert!(!process::same_program(
        "bismuth_timers-0a1b",
        "bismuth_timers"
    ));
    let me = process::running(std::process::id())
        .expect("can tell")
        .expect("this process runs");
    assert!(process::same_program(&this_file_name(), &me), "{me}");
    let mut ended = short_lived_child();
    ended.wait().expect("ended");
    assert_eq!(process::running(ended.id()), Ok(None));
}

#[test]
fn explicit_tests_allow_test_only_helpers_but_keep_selection_checks() {
    let root = crate::root();
    let visible = crate::map_rows::repository_files(&root).expect("lists");
    let mut options = Options {
        file: Some(root.join("xtask/src/skills.rs").display().to_string()),
        test: Some(process::words("--package xtask skills::")),
        ..Options::default()
    };
    for package in [None, Some("xtask".to_string())] {
        options.package = package;
        let selected = target(&root, &options, &visible).expect("explicit helper selected");
        assert_eq!(selected.files, ["xtask/src/skills.rs"]);
        assert_eq!(selected.tests, process::words("--package xtask skills::"));
        assert_eq!(selected.why, "given with --test");
    }
    options.package = Some("bismuth-timers".into());
    assert!(
        target(&root, &options, &visible)
            .unwrap_err()
            .contains("is not in the package")
    );
    options.package = Some("missing".into());
    assert!(
        target(&root, &options, &visible)
            .unwrap_err()
            .contains("no package")
    );
    options.package = None;
    assert!(
        target(&root, &options, &[])
            .unwrap_err()
            .contains("not a file git sees")
    );
    options.file = Some(root.join("docs/map.md").display().to_string());
    assert!(
        target(&root, &options, &visible)
            .unwrap_err()
            .contains("not a Rust file")
    );
    options.file = Some(root.join("xtask/src/skills.rs").display().to_string());
    options.test = None;
    assert!(
        target(&root, &options, &visible)
            .unwrap_err()
            .contains("not reached from")
    );
    options.file = None;
    options.package = Some("xtask".into());
    options.test = Some(process::words("--package xtask skills::"));
    let selected = target(&root, &options, &visible).expect("package selected");
    assert!(!selected.files.contains(&"xtask/src/skills.rs".into()));
    assert!(!selected.files.contains(&"xtask/src/mutate/tests.rs".into()));
}

#[test]
fn explicit_test_only_helpers_run_in_the_copy_without_mutating_tests() {
    for helper in ["helper.rs", "tests.rs"] {
        let scratch = Scratch(scratch_folder(&format!("explicit-helper-{helper}")));
        let root = &scratch.0;
        std::fs::create_dir_all(root.join("fixture/src")).expect("made");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"fixture\"]\nresolver = \"2\"\n",
        )
        .expect("written");
        std::fs::write(
            root.join("fixture/Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("written");
        std::fs::write(
            root.join("fixture/src/lib.rs"),
            format!("#[cfg(test)]\n#[path = \"{helper}\"]\nmod helper;\n"),
        )
        .expect("written");
        let file = format!("fixture/src/{helper}");
        std::fs::write(root.join(&file), "fn below(a: u8, b: u8) -> bool { a < b }\n#[test]\nfn strict() { assert!(!below(2, 2)); assert!(below(1, 2)); }\n").expect("written");
        let visible = mirror::all_files(root).expect("lists");
        let before = snapshot(root);
        let options = Options {
            file: Some(root.join(&file).display().to_string()),
            test: Some(process::words("--package fixture helper::")),
            ..Options::default()
        };
        let selected = target(root, &options, &visible).expect("explicit helper selected");
        let (mutations, _) = super::chosen(root, &options, &selected).expect("scans");
        assert_eq!(
            mutations.len(),
            1,
            "only the helper's comparison, never its test"
        );
        assert_eq!(mutations[0].line, 1);
        let (_copy, place) = copy_place(&format!("explicit-helper-copy-{helper}"));
        let results =
            plan_and_run(root, &options, &selected, visible, &place, &mut |_| {}).expect("runs");
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].1,
            Verdict::Noticed(Some("helper::strict".into()))
        );
        assert_eq!(snapshot(root), before, "caller's source tree is unchanged");
    }
}
