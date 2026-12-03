//! A small scanner for Rust source: enough of the language to tell code
//! from what is not code, for `cargo xtask mutate`.
//!
//! [`tokens`] splits a file into tokens and drops comments (nested block
//! comments and doc comments among them). Strings in every form (plain, raw
//! with any number of `#`, byte, C), character literals and lifetimes each
//! become one token, so nothing inside them is ever seen as code.
//!
//! [`Source::new`] then marks which tokens are code a mutation may change:
//! not attributes, not an item or statement under `#[test]` or a `cfg`
//! whose condition requires `test` (`test` itself, or `all(...)` with
//! `test` among its conditions; `any(...)` and `not(test)` are code), not
//! a `const` assertion (`const _: () = ...`, or a `const`
//! block), not `macro_rules!` definitions, and not the type-only parts of
//! items: function signatures, `impl` and `trait` headers, `where` clauses,
//! whole `struct`, `enum` and `union` items, `type` aliases and `use`
//! declarations. It also tells a `<` or `>` that brackets generic arguments
//! from one that compares; see [`Source::new`] for the rule.

/// What a token is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    /// A name or keyword, raw identifiers (`r#type`) included.
    Ident,
    /// A lifetime or loop label: `'a`.
    Lifetime,
    /// An integer literal, with its suffix.
    Int,
    /// A floating-point literal.
    Float,
    /// A string, byte string, C string or character literal, in any form.
    Literal,
    /// An operator or other punctuation, as Rust joins it (`<=`, `->`, ...).
    Punct,
    /// `(`, `[` or `{`.
    Open,
    /// `)`, `]` or `}`.
    Close,
}

/// One token: what it is and where it lies in the text, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// What it is.
    pub kind: Tok,
    /// Its first byte.
    pub start: usize,
    /// One past its last byte.
    pub end: usize,
}

/// The punctuation Rust joins into one token, longest first.
const JOINED: [&str; 25] = [
    "<<=", ">>=", "...", "..=", "::", "->", "=>", "==", "!=", "<=", ">=", "&&", "||", "+=", "-=",
    "*=", "/=", "%=", "^=", "&=", "|=", "<<", ">>", "..", "#!",
];

/// The 1-based line of byte `at` of `text`.
pub fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

// Rust Reference, Whitespace: Pattern_White_Space, not Unicode White_Space.
fn rust_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t'..='\r' | ' ' | '\u{85}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
    )
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (!c.is_ascii() && !rust_whitespace(c))
}

// Keep the scanner's permissive non-ASCII names, advancing by whole characters.
fn ident_end(text: &str, at: usize) -> usize {
    text[at..]
        .find(|c: char| !is_ident_start(c) && !c.is_ascii_digit())
        .map_or(text.len(), |end| at + end)
}

/// The end of the block comment that starts at `at`, nested ones included.
fn block_comment_end(s: &[u8], at: usize) -> Option<usize> {
    let (mut depth, mut i) = (0usize, at);
    while i + 1 < s.len() {
        if s[i] == b'/' && s[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if s[i] == b'*' && s[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// The end of the quoted string whose opening `"` is at `at`.
fn quoted_end(s: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    while i < s.len() {
        match s[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// The end of the raw string whose `#`s or opening `"` start at `at`.
fn raw_end(s: &[u8], at: usize) -> Option<usize> {
    let hashes = s[at..].iter().take_while(|byte| **byte == b'#').count();
    if s.get(at + hashes) != Some(&b'"') {
        return None;
    }
    let mut i = at + hashes + 1;
    while i < s.len() {
        if s[i] == b'"'
            && s[i + 1..]
                .iter()
                .take(hashes)
                .filter(|b| **b == b'#')
                .count()
                == hashes
        {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    None
}

/// The end of the character literal whose opening `'` is at `at`, or
/// `None` when the `'` starts a lifetime instead.
fn char_end(text: &str, at: usize) -> Option<usize> {
    let s = text.as_bytes();
    if s.get(at + 1) == Some(&b'\\') {
        let mut i = at + 3;
        while i < s.len() && s[i] != b'\'' && s[i] != b'\n' {
            i += 1;
        }
        return (s.get(i) == Some(&b'\'')).then_some(i + 1);
    }
    let next = text.get(at + 1..)?.chars().next()?;
    let after = at + 1 + next.len_utf8();
    (s.get(after) == Some(&b'\'')).then_some(after + 1)
}

/// The end of the number that starts at `at`, and whether it is an integer.
fn number_end(text: &str, at: usize) -> (usize, bool) {
    let s = text.as_bytes();
    let mut i = at;
    let radix = (s[at] == b'0')
        .then(|| s.get(at + 1).copied())
        .flatten()
        .filter(|byte| matches!(byte, b'x' | b'o' | b'b'));
    if radix.is_some() {
        i += 2;
        while i < s.len() && (s[i].is_ascii_hexdigit() || s[i] == b'_') {
            i += 1;
        }
        i = ident_end(text, i);
        return (i, true);
    }
    let mut integer = true;
    while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
        i += 1;
    }
    // A fraction: `1.5` or `1.`, but not `1..2`, `1.max(2)` or `x.0.1`'s
    // second dot.
    if s.get(i) == Some(&b'.')
        && s.get(i + 1) != Some(&b'.')
        && !text[i + 1..].chars().next().is_some_and(is_ident_start)
    {
        integer = false;
        i += 1;
        while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
            i += 1;
        }
    }
    if matches!(s.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(s.get(i + 1), Some(b'+' | b'-')));
        if s.get(i + 1 + sign).is_some_and(u8::is_ascii_digit) {
            integer = false;
            i += 1 + sign;
            while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
                i += 1;
            }
        }
    }
    let suffix = i;
    i = ident_end(text, i);
    if s.get(suffix) == Some(&b'f') {
        integer = false;
    }
    (i, integer)
}

/// Splits `text` into tokens, leaving out whitespace and comments. Fails on
/// a comment, string or character literal that does not end.
pub fn tokens(text: &str) -> Result<Vec<Token>, String> {
    let s = text.as_bytes();
    let unterminated =
        |what: &str, at: usize| format!("line {}: a {what} that does not end", line_of(text, at));
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let first = text[i..].chars().next().expect("inside the source");
        if rust_whitespace(first) {
            i += first.len_utf8();
            continue;
        }
        if c == b'/' && s.get(i + 1) == Some(&b'/') {
            while i < s.len() && s[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && s.get(i + 1) == Some(&b'*') {
            i = block_comment_end(s, i).ok_or_else(|| unterminated("block comment", i))?;
            continue;
        }
        let start = i;
        let (kind, end) = if is_ident_start(first) {
            let j = ident_end(text, i + first.len_utf8());
            let next = s.get(j).copied();
            match (&text[i..j], next) {
                ("b" | "c", Some(b'"')) => (
                    Tok::Literal,
                    quoted_end(s, j).ok_or_else(|| unterminated("string", start))?,
                ),
                ("b", Some(b'\'')) => (
                    Tok::Literal,
                    char_end(text, j).ok_or_else(|| unterminated("byte literal", start))?,
                ),
                ("r" | "br" | "cr", Some(b'"')) => (
                    Tok::Literal,
                    raw_end(s, j).ok_or_else(|| unterminated("raw string", start))?,
                ),
                ("r" | "br" | "cr", Some(b'#')) if matches!(s.get(j + 1), Some(b'#' | b'"')) => (
                    Tok::Literal,
                    raw_end(s, j).ok_or_else(|| unterminated("raw string", start))?,
                ),
                ("r", Some(b'#')) if text[j + 1..].chars().next().is_some_and(is_ident_start) => {
                    let k = ident_end(text, j + 1);
                    (Tok::Ident, k)
                }
                _ => (Tok::Ident, j),
            }
        } else if c.is_ascii_digit() {
            let (end, integer) = number_end(text, i);
            (if integer { Tok::Int } else { Tok::Float }, end)
        } else if c == b'"' {
            (
                Tok::Literal,
                quoted_end(s, i).ok_or_else(|| unterminated("string", start))?,
            )
        } else if c == b'\'' {
            match char_end(text, i) {
                Some(end) => (Tok::Literal, end),
                None => {
                    let j = ident_end(text, i + 1);
                    (Tok::Lifetime, j)
                }
            }
        } else if matches!(c, b'(' | b'[' | b'{') {
            (Tok::Open, i + 1)
        } else if matches!(c, b')' | b']' | b'}') {
            (Tok::Close, i + 1)
        } else {
            let joined = JOINED
                .iter()
                .find(|op| s[i..].starts_with(op.as_bytes()))
                .map_or(1, |op| op.len());
            // A character that is not ASCII outside a name: one token.
            let width = first.len_utf8();
            (Tok::Punct, i + joined.max(width))
        };
        out.push(Token { kind, start, end });
        i = end;
    }
    Ok(out)
}

/// Keywords after which an expression has not ended, so that a following
/// `-`, `*`, `&&`, `!` or `<` is not a binary operator.
const NOT_EXPRESSION_ENDS: [&str; 33] = [
    "as", "async", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "static", "struct", "trait", "type", "unsafe", "use", "where", "while", "yield",
];

/// The names of Rust's primitive types: a `<` after one opens generic
/// arguments, as in `x as u64 < y`, which Rust itself refuses.
const PRIMITIVES: [&str; 17] = [
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32",
    "f64", "bool", "char", "str",
];

/// A file's tokens with what [`Source::new`] worked out about each.
pub struct Source<'a> {
    /// The file's text.
    pub text: &'a str,
    /// Its tokens.
    pub tokens: Vec<Token>,
    /// For each token, whether a mutation may change it.
    pub code: Vec<bool>,
    /// For each `<`, `>`, `<<` or `>>`, whether it brackets generic
    /// arguments rather than compares or shifts.
    pub generic: Vec<bool>,
    /// For each token, whether it lies inside generic arguments.
    pub in_generics: Vec<bool>,
    /// For each bracket, the index of its partner.
    pub partner: Vec<usize>,
    /// For each token, the index of the bracket it lies in, if any.
    pub parent: Vec<Option<usize>>,
}

impl<'a> Source<'a> {
    /// Scans `text` and marks its code.
    ///
    /// A `<` opens generic arguments when what comes before it cannot end
    /// an expression (`::<`, `impl<`, `(<T as X>`), when it follows a name
    /// that looks like a type (`Vec<`, `T<`, `u8<`), or when it follows the
    /// name of an item being declared (`fn f<`). Otherwise it compares. A
    /// `>` closes generic arguments while some are open at its bracket
    /// depth, and compares otherwise; `>>` closes two. A `;`, `&&`, `||` or
    /// the end of a `{ }` block forgets any left open, so one guessed wrong
    /// does not spread. A name looks like a type when it starts with a
    /// capital and has a small letter (`Vec`, not `MAX`), is a single
    /// capital (`T`), or is a primitive type.
    pub fn new(text: &'a str) -> Result<Source<'a>, String> {
        let tokens = tokens(text)?;
        let n = tokens.len();
        let mut source = Source {
            text,
            code: vec![true; n],
            generic: vec![false; n],
            in_generics: vec![false; n],
            partner: (0..n).collect(),
            parent: vec![None; n],
            tokens,
        };
        source.pair_brackets()?;
        source.mark_attributes_and_tests();
        source.mark_items();
        source.classify_angles();
        Ok(source)
    }

    /// The text of token `i`.
    pub fn text_of(&self, i: usize) -> &'a str {
        &self.text[self.tokens[i].start..self.tokens[i].end]
    }

    /// Whether token `i` exists and is the punctuation or name `what`.
    pub fn is(&self, i: usize, what: &str) -> bool {
        i < self.tokens.len() && self.text_of(i) == what
    }

    fn pair_brackets(&mut self) -> Result<(), String> {
        let mut open: Vec<usize> = Vec::new();
        for i in 0..self.tokens.len() {
            self.parent[i] = open.last().copied();
            match self.tokens[i].kind {
                Tok::Open => open.push(i),
                Tok::Close => {
                    let start = open.pop().ok_or_else(|| {
                        format!(
                            "line {}: a `{}` with no opening bracket",
                            line_of(self.text, self.tokens[i].start),
                            self.text_of(i)
                        )
                    })?;
                    self.partner[start] = i;
                    self.partner[i] = start;
                    self.parent[i] = open.last().copied();
                }
                _ => {}
            }
        }
        match open.last() {
            Some(&at) => Err(format!(
                "line {}: a `{}` that is not closed",
                line_of(self.text, self.tokens[at].start),
                self.text_of(at)
            )),
            None => Ok(()),
        }
    }

    fn unmark(&mut self, from: usize, to: usize) {
        for flag in &mut self.code[from..=to.min(self.tokens.len() - 1)] {
            *flag = false;
        }
    }

    /// Whether the attribute whose `[` is at `open` is `test`, or a `cfg`
    /// whose condition requires `test` ([`Source::requires_test`]).
    fn is_test_attribute(&self, open: usize) -> bool {
        let close = self.partner[open];
        if self.is(open + 1, "test") && close == open + 2 {
            return true;
        }
        self.is(open + 1, "cfg")
            && self.is(open + 2, "(")
            && self.partner[open + 2] + 1 == close
            && self.requires_test(open + 3, self.partner[open + 2])
    }

    /// Whether the `cfg` condition in tokens `from..to` holds only when
    /// `test` is set: it is the word `test`, or `all(...)` with such a
    /// condition among its own. `any(...)`, `not(...)` and everything else
    /// are taken as code.
    fn requires_test(&self, from: usize, to: usize) -> bool {
        if to == from + 1 {
            return self.is(from, "test");
        }
        if !(self.is(from, "all") && self.is(from + 1, "(") && self.partner[from + 1] + 1 == to) {
            return false;
        }
        let end = self.partner[from + 1];
        let (mut start, mut i) = (from + 2, from + 2);
        while i <= end {
            if i == end || self.is(i, ",") {
                if i > start && self.requires_test(start, i) {
                    return true;
                }
                start = i + 1;
            } else if self.tokens[i].kind == Tok::Open {
                i = self.partner[i];
            }
            i += 1;
        }
        false
    }

    /// The last token of the item or statement that starts at `start`: the
    /// `}` closing a block statement or the body of an item with one, else
    /// its `;`, else the token before the bracket that closes the block it
    /// is in.
    pub fn item_end(&self, start: usize) -> usize {
        if self.is(start, "{") {
            return self.partner[start];
        }
        let braced = [
            "fn",
            "mod",
            "impl",
            "trait",
            "struct",
            "enum",
            "union",
            "macro_rules",
        ];
        let mut has_body = false;
        let mut i = start;
        while i < self.tokens.len() {
            let word = self.text_of(i);
            if braced.contains(&word) {
                has_body = true;
            }
            match self.tokens[i].kind {
                Tok::Open if has_body && word == "{" => return self.partner[i],
                Tok::Open => i = self.partner[i],
                Tok::Close => return i.saturating_sub(1).max(start),
                Tok::Punct if word == ";" => return i,
                _ => {}
            }
            i += 1;
        }
        self.tokens.len() - 1
    }

    fn mark_attributes_and_tests(&mut self) {
        let mut i = 0;
        while i < self.tokens.len() {
            let inner = self.is(i, "#!") || (self.is(i, "#") && self.is(i + 1, "!"));
            let open = if self.is(i, "#!") {
                i + 1
            } else if inner {
                i + 2
            } else {
                i + 1
            };
            if !(self.is(i, "#") || self.is(i, "#!")) || !self.is(open, "[") {
                i += 1;
                continue;
            }
            let close = self.partner[open];
            self.unmark(i, close);
            if self.is_test_attribute(open) {
                if inner {
                    // The whole file, or the block the attribute is in.
                    match self.parent[i] {
                        Some(block) => {
                            let end = self.partner[block];
                            self.unmark(block, end);
                        }
                        None => self.unmark(0, self.tokens.len() - 1),
                    }
                } else {
                    // Further attributes, then the item they belong to.
                    let mut start = close + 1;
                    while self.is(start, "#") && self.is(start + 1, "[") {
                        start = self.partner[start + 1] + 1;
                    }
                    if start < self.tokens.len() {
                        let end = self.item_end(start);
                        self.unmark(close, end);
                    }
                }
            }
            i = close + 1;
        }
    }

    /// The first `{` or `;` at the depth of `from`, from `from` on, jumping
    /// over brackets of other kinds; the last token if there is none.
    fn body_or_end(&self, from: usize) -> usize {
        let mut i = from;
        while i < self.tokens.len() {
            match self.tokens[i].kind {
                Tok::Open if self.text_of(i) == "{" => return i,
                Tok::Open => i = self.partner[i],
                Tok::Close => return i.saturating_sub(1),
                Tok::Punct if self.text_of(i) == ";" => return i,
                _ => {}
            }
            i += 1;
        }
        self.tokens.len() - 1
    }

    /// Whether an item could start at token `i`: at the start of the file,
    /// after a `;`, a `{`, a `}`, an attribute or a qualifier.
    fn at_item_start(&self, i: usize) -> bool {
        i == 0
            || matches!(
                self.text_of(i - 1),
                ";" | "{" | "}" | "]" | "pub" | "unsafe" | "default" | ")"
            )
    }

    fn mark_items(&mut self) {
        let last = self.tokens.len().saturating_sub(1);
        let mut i = 0;
        while i < self.tokens.len() {
            if self.tokens[i].kind != Tok::Ident {
                i += 1;
                continue;
            }
            let word = self.text_of(i);
            let end = match word {
                "macro_rules" if self.is(i + 1, "!") => {
                    let body = (i + 2..self.tokens.len())
                        .find(|at| self.tokens[*at].kind == Tok::Open)
                        .unwrap_or(last);
                    let close = self.partner[body];
                    Some(if self.is(close + 1, ";") {
                        close + 1
                    } else {
                        close
                    })
                }
                "const" if self.is(i + 1, "{") => Some(self.partner[i + 1]),
                "const"
                    if self.is(i + 1, "_")
                        || (self.is(i + 2, ":") && self.is(i + 3, "(") && self.is(i + 4, ")")) =>
                {
                    Some(self.item_end(i))
                }
                "fn" if !self.is(i + 1, "(") => {
                    let stop = self.body_or_end(i + 1);
                    Some(if self.is(stop, "{") { stop - 1 } else { stop })
                }
                "struct" | "enum" | "union"
                    if self.tokens.get(i + 1).is_some_and(|t| t.kind == Tok::Ident) =>
                {
                    let stop = self.body_or_end(i + 1);
                    let stop = if self.is(stop, "{") {
                        self.partner[stop]
                    } else {
                        stop
                    };
                    Some(if self.is(stop + 1, ";") {
                        stop + 1
                    } else {
                        stop
                    })
                }
                "impl" | "trait" if self.at_item_start(i) => {
                    let stop = self.body_or_end(i + 1);
                    Some(if self.is(stop, "{") { stop - 1 } else { stop })
                }
                "where" => {
                    let stop = self.body_or_end(i + 1);
                    Some(if self.is(stop, "{") { stop - 1 } else { stop })
                }
                "type" | "use" if self.at_item_start(i) => Some(self.body_or_end(i + 1)),
                _ => None,
            };
            match end {
                Some(end) if end >= i => {
                    self.unmark(i, end);
                    // A body is code again; go on inside it.
                    i += 1;
                    if !matches!(word, "fn" | "impl" | "trait" | "where") {
                        i = end + 1;
                    }
                }
                _ => i += 1,
            }
        }
    }

    /// Whether an expression can end at token `i`, so that an operator
    /// after it is binary.
    pub fn ends_expression(&self, i: usize) -> bool {
        match self.tokens[i].kind {
            Tok::Ident => !NOT_EXPRESSION_ENDS.contains(&self.text_of(i)),
            Tok::Int | Tok::Float | Tok::Literal => true,
            Tok::Close => self.text_of(i) != "}",
            Tok::Punct => self.text_of(i) == "?" || (self.generic[i] && self.text_of(i) != "<"),
            Tok::Lifetime | Tok::Open => false,
        }
    }

    /// Whether the name `word` looks like a type.
    fn looks_like_type(word: &str) -> bool {
        let mut chars = word.chars();
        let first_capital = chars.next().is_some_and(|c| c.is_ascii_uppercase());
        (first_capital && (word.len() == 1 || word.chars().any(|c| c.is_ascii_lowercase())))
            || PRIMITIVES.contains(&word)
    }

    /// Whether the `<` or `<<` at `i` opens generic arguments.
    fn opens_generics(&self, i: usize) -> bool {
        if i == 0 || !self.ends_expression(i - 1) {
            return true;
        }
        let before = self.text_of(i - 1);
        self.tokens[i - 1].kind == Tok::Ident
            && (Self::looks_like_type(before)
                || (i >= 2
                    && matches!(
                        self.text_of(i - 2),
                        "fn" | "struct" | "enum" | "trait" | "type" | "union"
                    )))
    }

    fn classify_angles(&mut self) {
        // How many generic argument lists are open, per bracket depth.
        let mut open: Vec<usize> = vec![0];
        for i in 0..self.tokens.len() {
            let depth = open.len() - 1;
            self.in_generics[i] = open[depth] > 0;
            match (self.tokens[i].kind, self.text_of(i)) {
                (Tok::Open, _) => open.push(0),
                (Tok::Close, close) => {
                    open.pop();
                    if open.is_empty() {
                        open.push(0);
                    }
                    if close == "}" {
                        let depth = open.len() - 1;
                        open[depth] = 0;
                    }
                }
                (Tok::Punct, "<") if self.opens_generics(i) => {
                    self.generic[i] = true;
                    open[depth] += 1;
                }
                (Tok::Punct, "<<") if self.opens_generics(i) => {
                    self.generic[i] = true;
                    open[depth] += 2;
                }
                (Tok::Punct, ">") if open[depth] > 0 => {
                    self.generic[i] = true;
                    open[depth] -= 1;
                }
                (Tok::Punct, ">>") if open[depth] > 0 => {
                    self.generic[i] = true;
                    open[depth] = open[depth].saturating_sub(2);
                }
                (Tok::Punct, ";" | "&&" | "||") => open[depth] = 0,
                _ => {}
            }
        }
    }
}
