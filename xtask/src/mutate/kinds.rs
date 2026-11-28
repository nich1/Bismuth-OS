//! The changes `cargo xtask mutate` makes, and where in a file it makes
//! them. Each is a span of the file's text and what replaces it, at a token
//! [`Source`] marked as code.

use super::scan::{Source, Tok};

/// A kind of change, by the short name the report and `--only` use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `<` and `<=`, `>` and `>=`, `==` and `!=`, each for the other.
    Compare,
    /// `+` and `-`, `*` and `/`, and their assignment forms, each for the
    /// other.
    Arith,
    /// `checked_`, `wrapping_` and `saturating_` methods: `add` and `sub`,
    /// `mul` and `div`, each for the other.
    Method,
    /// `&&` and `||`, each for the other.
    Logic,
    /// `true` and `false`, each for the other.
    Bool,
    /// A `!` that negates, removed.
    Not,
    /// An integer literal: 0 made 1, any other made one more and one less.
    Int,
    /// `<<` and `>>`, and their assignment forms, each for the other.
    Shift,
    /// A guard clause, `if <condition> { return ...; }` with no `else` and
    /// no `?` in the condition, removed.
    Guard,
    /// A statement `return Err(...);` or `return None;` that is not the
    /// whole of a guard clause, removed.
    Return,
}

/// Every kind, in the order the report and the usage text name them.
pub const KINDS: [Kind; 10] = [
    Kind::Compare,
    Kind::Arith,
    Kind::Method,
    Kind::Logic,
    Kind::Bool,
    Kind::Not,
    Kind::Int,
    Kind::Shift,
    Kind::Guard,
    Kind::Return,
];

impl Kind {
    /// The kind's short name.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Compare => "compare",
            Kind::Arith => "arith",
            Kind::Method => "method",
            Kind::Logic => "logic",
            Kind::Bool => "bool",
            Kind::Not => "not",
            Kind::Int => "int",
            Kind::Shift => "shift",
            Kind::Guard => "guard",
            Kind::Return => "return",
        }
    }

    /// The kind named `name`.
    pub fn named(name: &str) -> Option<Kind> {
        KINDS.into_iter().find(|kind| kind.name() == name)
    }
}

/// One change to a file: replace bytes `start..end` with `replacement`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// What kind of change it is.
    pub kind: Kind,
    /// The first byte replaced.
    pub start: usize,
    /// One past the last byte replaced.
    pub end: usize,
    /// What replaces them.
    pub replacement: String,
}

/// Operators swapped for their neighbour.
const SWAPS: [(&str, &str, Kind); 16] = [
    ("<", "<=", Kind::Compare),
    ("<=", "<", Kind::Compare),
    (">", ">=", Kind::Compare),
    (">=", ">", Kind::Compare),
    ("==", "!=", Kind::Compare),
    ("!=", "==", Kind::Compare),
    ("+", "-", Kind::Arith),
    ("-", "+", Kind::Arith),
    ("*", "/", Kind::Arith),
    ("/", "*", Kind::Arith),
    ("&&", "||", Kind::Logic),
    ("||", "&&", Kind::Logic),
    ("<<", ">>", Kind::Shift),
    (">>", "<<", Kind::Shift),
    ("<<=", ">>=", Kind::Shift),
    (">>=", "<<=", Kind::Shift),
];

/// Assignment operators swapped, which need no check that they are binary.
const ASSIGNMENTS: [(&str, &str); 4] = [("+=", "-="), ("-=", "+="), ("*=", "/="), ("/=", "*=")];

/// The method name swapped for each method name.
fn swapped_method(name: &str) -> Option<String> {
    let (family, operation) = ["checked_", "wrapping_", "saturating_"]
        .iter()
        .find_map(|family| Some((*family, name.strip_prefix(family)?)))?;
    let other = match operation {
        "add" => "sub",
        "sub" => "add",
        "mul" => "div",
        "div" => "mul",
        _ => return None,
    };
    Some(format!("{family}{other}"))
}

/// The integer literal `literal` with its value changed by `delta` (+1 or
/// -1), in the same base, with the same prefix, case, suffix and number of
/// digits (leading zeros kept, outside base 10), and without `_`
/// separators; `None` if it would leave the range of `u128` or go below 0.
pub fn nudged(literal: &str, delta: i8) -> Option<String> {
    let (prefix, radix) = match literal.get(..2) {
        Some("0x") => ("0x", 16),
        Some("0o") => ("0o", 8),
        Some("0b") => ("0b", 2),
        _ => ("", 10),
    };
    let rest = &literal[prefix.len()..];
    let digits_end = rest
        .find(|c: char| !(c == '_' || c.is_digit(radix)))
        .unwrap_or(rest.len());
    let (digits, suffix) = rest.split_at(digits_end);
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    let value = u128::from_str_radix(&digits, radix).ok()?;
    let value = if delta > 0 {
        value.checked_add(1)?
    } else {
        value.checked_sub(1)?
    };
    let mut text = match radix {
        16 => format!("{value:x}"),
        8 => format!("{value:o}"),
        2 => format!("{value:b}"),
        _ => value.to_string(),
    };
    if digits.chars().any(|c| c.is_ascii_uppercase()) {
        text = text.to_ascii_uppercase();
    }
    // Leading zeros kept in a hexadecimal, octal or binary literal.
    if radix != 10 && text.len() < digits.len() {
        text = format!("{}{text}", "0".repeat(digits.len() - text.len()));
    }
    Some(format!("{prefix}{text}{suffix}"))
}

/// Whether token `i` starts a statement: it follows `{`, `;` or `}`.
fn starts_statement(source: &Source, i: usize) -> bool {
    i == 0 || matches!(source.text_of(i - 1), "{" | ";" | "}")
}

/// The index of the first `;` at the depth of `from`, before the end of
/// the block `from` is in, jumping over brackets.
fn statement_end(source: &Source, from: usize) -> Option<usize> {
    let mut i = from;
    while i < source.tokens.len() {
        match source.tokens[i].kind {
            Tok::Open => i = source.partner[i],
            Tok::Close => return None,
            Tok::Punct if source.text_of(i) == ";" => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// The guard clause starting at the `if` at `i`, as the index of the `}`
/// that ends it.
fn guard_at(source: &Source, i: usize) -> Option<usize> {
    if !source.is(i, "if") || !starts_statement(source, i) {
        return None;
    }
    let mut j = i + 1;
    while j < source.tokens.len() && !source.is(j, "{") {
        if source.tokens[j].kind == Tok::Open {
            j = source.partner[j];
        } else if source.tokens[j].kind == Tok::Close || source.is(j, "?") || source.is(j, ";") {
            return None;
        }
        j += 1;
    }
    if j == i + 1 || j >= source.tokens.len() {
        return None;
    }
    // `?` inside a bracket of the condition counts too.
    if (i + 1..j).any(|k| source.is(k, "?")) {
        return None;
    }
    let close = source.partner[j];
    if !source.is(j + 1, "return") {
        return None;
    }
    let single = match statement_end(source, j + 1) {
        Some(semicolon) => semicolon + 1 == close,
        None => true,
    };
    let no_else = !source.is(close + 1, "else");
    let all_code = (i..=close).all(|k| source.code[k]);
    (single && no_else && all_code).then_some(close)
}

/// Every change `cargo xtask mutate` would make to the file `text`, in the
/// order they appear in it.
pub fn changes(text: &str) -> Result<Vec<Change>, String> {
    let source = Source::new(text)?;
    let mut found = Vec::new();
    let tokens = &source.tokens;
    let mut guards: Vec<(usize, usize)> = Vec::new();
    for i in 0..tokens.len() {
        if !source.code[i] {
            continue;
        }
        let token = tokens[i];
        let word = source.text_of(i);
        let binary = i > 0 && source.ends_expression(i - 1);
        let mut change = |kind: Kind, start: usize, end: usize, replacement: &str| {
            found.push(Change {
                kind,
                start,
                end,
                replacement: replacement.to_string(),
            });
        };
        match token.kind {
            Tok::Punct if source.in_generics[i] || source.generic[i] => {}
            Tok::Punct => {
                if let Some((_, to, kind)) = SWAPS.iter().find(|(from, _, _)| *from == word) {
                    if binary {
                        change(*kind, token.start, token.end, to);
                    }
                } else if let Some((_, to)) = ASSIGNMENTS.iter().find(|(from, _)| *from == word) {
                    change(Kind::Arith, token.start, token.end, to);
                } else if word == "!" && !binary {
                    change(Kind::Not, token.start, token.end, "");
                }
            }
            Tok::Ident => match word {
                "true" => change(Kind::Bool, token.start, token.end, "false"),
                "false" => change(Kind::Bool, token.start, token.end, "true"),
                "if" => {
                    if let Some(close) = guard_at(&source, i) {
                        guards.push((i, close));
                        change(Kind::Guard, token.start, tokens[close].end, "");
                    }
                }
                "return"
                    if starts_statement(&source, i)
                        && (source.is(i + 1, "None") || source.is(i + 1, "Err")) =>
                {
                    let inside_guard = guards.iter().any(|(from, to)| (*from..=*to).contains(&i));
                    if let Some(end) = statement_end(&source, i + 1)
                        && !inside_guard
                        && (i..=end).all(|k| source.code[k])
                    {
                        change(Kind::Return, token.start, tokens[end].end, "");
                    }
                }
                _ => {
                    let after_dot = i > 0 && matches!(source.text_of(i - 1), "." | "::");
                    if let Some(other) = swapped_method(word).filter(|_| after_dot) {
                        change(Kind::Method, token.start, token.end, &other);
                    }
                }
            },
            Tok::Int => {
                let field = i > 0 && source.is(i - 1, ".");
                let array_length = i > 0
                    && source.is(i - 1, ";")
                    && source.parent[i].is_some_and(|open| source.is(open, "["));
                if field || array_length || source.in_generics[i] {
                    continue;
                }
                // 0 has no value below it, so it is only made 1.
                for delta in [1, -1] {
                    if let Some(other) = nudged(word, delta) {
                        change(Kind::Int, token.start, token.end, &other);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(found)
}
