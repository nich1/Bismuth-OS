//! What the boot test measures that the documents would otherwise state by
//! hand: the `stack=` figures of the kernel's `PHYSICAL MAP`, `ACPI`,
//! `TIMER` and `PCI WALK` lines in every scenario, stored in
//! `snapshots/stack.txt` and compared after each boot test, and the count
//! of scenarios the documents state in words, held to the number the boot
//! test runs.
//!
//! See "Before-and-after snapshots" in `docs/testing.md`.

use std::collections::BTreeMap;

/// Where the expected stack figures are stored, relative to the
/// repository root.
pub const STORED: &str = "snapshots/stack.txt";

/// One line's stack figure: its name in the snapshot, the start of the
/// kernel's line that carries it, and the bound the boot test holds it to.
pub struct Figure {
    pub name: &'static str,
    pub line: &'static str,
    pub bound: u64,
}

/// The kernel's four stack figures, in the order a boot prints them.
pub const FIGURES: [Figure; 4] = [
    Figure {
        name: "PHYSICAL MAP",
        line: "BISMUTH KERNEL PHYSICAL MAP ",
        bound: crate::PROOF_STACK_LIMIT,
    },
    Figure {
        name: "ACPI",
        line: "BISMUTH KERNEL ACPI processors=",
        bound: crate::ACPI_STACK_LIMIT,
    },
    Figure {
        name: "TIMER",
        line: "BISMUTH KERNEL TIMER clock=",
        bound: crate::TIMER_STACK_LIMIT,
    },
    Figure {
        name: "PCI WALK",
        line: "BISMUTH KERNEL PCI WALK ",
        bound: crate::WALK_STACK_LIMIT,
    },
];

/// The stack figures of each scenario: by scenario name, then by figure
/// name. A scenario that prints none has an empty entry.
pub type Measured = BTreeMap<String, BTreeMap<String, u64>>;

/// The stack figures among a scenario's `lines`, by figure name: the
/// number after ` stack=` on each line that starts as one of [`FIGURES`]
/// does.
pub fn stack_figures(lines: &[&str]) -> BTreeMap<String, u64> {
    let mut found = BTreeMap::new();
    for line in lines {
        let Some(figure) = FIGURES.iter().find(|f| line.starts_with(f.line)) else {
            continue;
        };
        let Some((_, after)) = line.rsplit_once(" stack=") else {
            continue;
        };
        let digits = after.split(' ').next().unwrap_or("");
        if let Ok(value) = digits.parse() {
            found.insert(figure.name.to_string(), value);
        }
    }
    found
}

/// The value most of `values` share, the smaller of a tie.
fn common(values: &[u64]) -> Option<u64> {
    let mut counts = BTreeMap::new();
    for &value in values {
        *counts.entry(value).or_insert(0usize) += 1;
    }
    // The first of the most frequent, in ascending order of value.
    let most = counts.values().copied().max()?;
    counts
        .into_iter()
        .find(|&(_, count)| count == most)
        .map(|(value, _)| value)
}

/// Each figure's value in each scenario that prints it, by scenario name.
fn by_figure<'m>(measured: &'m Measured, figure: &str) -> Vec<(&'m str, u64)> {
    measured
        .iter()
        .filter_map(|(scenario, figures)| figures.get(figure).map(|&v| (scenario.as_str(), v)))
        .collect()
}

/// More scenarios than this sharing the deepest figure are counted, not
/// named.
const DEEPEST_NAMED: usize = 3;

/// The snapshot of `measured`: for each figure, the value most scenarios
/// share, then each other value by scenario, then the deepest and how far
/// it is under the bound; then each scenario with the figures it prints.
pub fn format(measured: &Measured) -> String {
    let mut out = String::new();
    for figure in &FIGURES {
        let values = by_figure(measured, figure.name);
        let all: Vec<u64> = values.iter().map(|&(_, v)| v).collect();
        let (Some(shared), Some(&deepest)) = (common(&all), all.iter().max()) else {
            continue;
        };
        let name = figure.name;
        out.push_str(&format!("{name} stack: {shared}\n"));
        for &(scenario, value) in &values {
            if value != shared {
                out.push_str(&format!("{name} stack in {scenario}: {value}\n"));
            }
        }
        let at: Vec<&str> = values
            .iter()
            .filter(|&&(_, v)| v == deepest)
            .map(|&(scenario, _)| scenario)
            .collect();
        let at = if at.len() > DEEPEST_NAMED {
            format!("{} scenarios", at.len())
        } else {
            at.join(", ")
        };
        out.push_str(&format!(
            "{name} stack deepest: {deepest} in {at}; {} under the bound of {}\n",
            figure.bound.saturating_sub(deepest),
            figure.bound
        ));
    }
    for (scenario, figures) in measured {
        let printed = if figures.is_empty() {
            "none".to_string()
        } else if figures.len() == FIGURES.len() {
            "all".to_string()
        } else {
            FIGURES
                .iter()
                .filter(|f| figures.contains_key(f.name))
                .map(|f| f.name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!("scenario {scenario}: {printed}\n"));
    }
    out
}

/// A stored snapshot read back: the figures of each scenario it lists, and
/// the value each figure's scenarios share.
fn parse(text: &str) -> (Measured, BTreeMap<String, u64>) {
    let mut shared = BTreeMap::new();
    let mut others: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut scenarios: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("scenario ") {
            let Some((scenario, printed)) = rest.split_once(": ") else {
                continue;
            };
            let names: Vec<String> = match printed {
                "none" => Vec::new(),
                "all" => FIGURES.iter().map(|f| f.name.to_string()).collect(),
                list => list.split(", ").map(str::to_string).collect(),
            };
            scenarios.push((scenario.to_string(), names));
            continue;
        }
        let Some(figure) = FIGURES
            .iter()
            .find(|f| line.starts_with(&format!("{} stack", f.name)))
        else {
            continue;
        };
        let rest = &line[figure.name.len() + " stack".len()..];
        let (scenario, value) = if let Some(value) = rest.strip_prefix(": ") {
            (None, value)
        } else if let Some((scenario, value)) =
            rest.strip_prefix(" in ").and_then(|r| r.split_once(": "))
        {
            (Some(scenario), value)
        } else {
            continue;
        };
        let Ok(value) = value.parse::<u64>() else {
            continue;
        };
        match scenario {
            None => {
                shared.insert(figure.name.to_string(), value);
            }
            Some(scenario) => {
                others.insert((figure.name.to_string(), scenario.to_string()), value);
            }
        }
    }
    let mut measured = Measured::new();
    for (scenario, names) in scenarios {
        let figures = names
            .into_iter()
            .filter_map(|name| {
                let key = (name.clone(), scenario.clone());
                let value = others.get(&key).or_else(|| shared.get(&name))?;
                Some((name, *value))
            })
            .collect();
        measured.insert(scenario, figures);
    }
    (measured, shared)
}

/// How far `now` is from `before`, with its sign: `+32`, `-16`.
fn moved(before: u64, now: u64) -> String {
    format!("{:+}", i128::from(now) - i128::from(before))
}

/// Says which figure moved in which scenario, and by how much, between the
/// stored snapshot `stored` and `measured`, or `None` if `stored` is the
/// snapshot of `measured`. When the value most scenarios share moved, that
/// is one line, and after it a scenario is named whenever its own figure
/// moved by another amount than the shared value did, in signed bytes,
/// with its old and new figure, or, if its figure stayed where it was,
/// saying it did not move; a scenario whose figure moved by exactly the
/// shared value's amount is not named. When the shared value did not
/// move, a scenario is named if its figure moved. A scenario added or
/// gone, and a figure a scenario started or stopped printing, are each a
/// line of their own. When no figure moved but the text differs anyway (a
/// line edited by hand other than a figure's), the lines that differ are
/// shown.
pub fn compare(stored: &str, measured: &Measured) -> Option<String> {
    let now = format(measured);
    if stored.lines().eq(now.lines()) {
        return None;
    }
    let (before, shared_before) = parse(stored);
    let mut out = String::new();
    for scenario in before.keys().filter(|s| !measured.contains_key(*s)) {
        out.push_str(&format!("scenario {scenario}: in {STORED}, not run now\n"));
    }
    for scenario in measured.keys().filter(|s| !before.contains_key(*s)) {
        out.push_str(&format!("scenario {scenario}: run now, not in {STORED}\n"));
    }
    for figure in &FIGURES {
        let name = figure.name;
        let values: Vec<u64> = by_figure(measured, name).iter().map(|&(_, v)| v).collect();
        // How far the value most scenarios share moved, if it did.
        let mut shared_move = 0;
        if let (Some(was), Some(is)) = (shared_before.get(name).copied(), common(&values))
            && was != is
        {
            shared_move = i128::from(is) - i128::from(was);
            out.push_str(&format!(
                "{name} stack, the value most scenarios share: {was} in {STORED}, {is} now ({})\n",
                moved(was, is)
            ));
        }
        for (scenario, figures) in measured {
            let Some(old) = before.get(scenario) else {
                continue;
            };
            match (old.get(name).copied(), figures.get(name).copied()) {
                (Some(a), Some(b)) if i128::from(b) - i128::from(a) == shared_move => {}
                (Some(a), Some(b)) if a == b => out.push_str(&format!(
                    "{name} stack in {scenario}: {a} in {STORED} and now: it did not move\n"
                )),
                (Some(a), Some(b)) => {
                    out.push_str(&format!(
                        "{name} stack in {scenario}: {a} in {STORED}, {b} now ({})\n",
                        moved(a, b)
                    ));
                }
                (Some(a), None) => out.push_str(&format!(
                    "{name} stack in {scenario}: {a} in {STORED}, not printed now\n"
                )),
                (None, Some(b)) => out.push_str(&format!(
                    "{name} stack in {scenario}: not in {STORED}, {b} now\n"
                )),
                _ => {}
            }
        }
    }
    if out.is_empty() {
        out = crate::footprint::difference(stored, &now)?;
    }
    Some(out)
}

/// What the boot test does with the stack figures once every scenario has
/// run.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Store this text in [`STORED`].
    Write(String),
    /// The figures are the stored ones: nothing to do.
    Matches,
    /// Fail the boot test with this message.
    Fail(String),
}

/// What reading [`STORED`] gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    /// There is no such file.
    Missing,
    /// Its text.
    Text(String),
    /// It could not be read, for this reason.
    Unreadable(String),
}

/// Decides what follows a run whose scenarios `failed` (by name) and whose
/// passing scenarios gave `measured`, with `update` if `--update` was
/// asked for and `stored` what reading [`STORED`] gave. In this order: any
/// failed scenario means nothing is compared or written, with or without
/// `update`, whatever was read; with `update` the snapshot of `measured` is
/// written, whatever was read, even the same text; without it nothing is
/// ever written: a missing file fails, saying how to make one, an
/// unreadable one fails with why, and stored figures that differ fail,
/// naming each that moved.
pub fn after_run(failed: &[&str], measured: &Measured, update: bool, stored: &Stored) -> Outcome {
    if !failed.is_empty() {
        return Outcome::Fail(format!(
            "boot scenarios failed: {}; the stack figures were neither compared nor stored",
            failed.join(", ")
        ));
    }
    if update {
        return Outcome::Write(format(measured));
    }
    let stored = match stored {
        Stored::Missing => {
            return Outcome::Fail(format!(
                "there is no {STORED}: run `cargo xtask test --update` to create it"
            ));
        }
        Stored::Unreadable(reason) => {
            return Outcome::Fail(format!(
                "could not read {STORED}: {reason}; `cargo xtask test --update` writes it anew"
            ));
        }
        Stored::Text(text) => text,
    };
    match compare(stored, measured) {
        None => Outcome::Matches,
        Some(difference) => Outcome::Fail(format!(
            "the stack figures differ from {STORED}:\n{difference}\
             If the change is intended, run `cargo xtask test --update`, commit {STORED} \
             and say in the pull request why each figure moved"
        )),
    }
}

/// `n` in words, as the documents write a count: `fifty`, `thirty-eight`.
/// `None` past 99.
pub fn words(n: usize) -> Option<String> {
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    match n {
        0..20 => Some(ONES[n].to_string()),
        20..100 if n.is_multiple_of(10) => Some(TENS[n / 10].to_string()),
        20..100 => Some(format!("{}-{}", TENS[n / 10], ONES[n % 10])),
        _ => None,
    }
}

/// Every word `text` has between `before` and `after`, a word being
/// lowercase letters and hyphens.
fn stated<'t>(text: &'t str, before: &str, after: &str) -> Vec<&'t str> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices(before) {
        let rest = &text[at + before.len()..];
        let word = rest
            .split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
            .next()
            .unwrap_or("");
        if !word.is_empty() && rest[word.len()..].starts_with(after) {
            found.push(word);
        }
    }
    found
}

/// How a document states the count of scenarios and of table rows.
const TOTAL_FORM: &str = "\"There are <n> scenarios: the <n> rows of the table\"";
/// How many words of what follows are quoted when the table's rows are not
/// stated as a count.
const FOUND_WORDS: usize = 7;
/// How a document states the count of fault scenarios.
const FAULTS_FORM: &str = "\"the <n> fault scenarios\"";

/// The words of `text` joined by one space, whatever whitespace was
/// between them (a line break, indentation, several spaces), except that a
/// word ending in a lowercase letter and a hyphen joins the next word with
/// no space, so that a number word split at its hyphen, at a line break or
/// not (`thirty-` then `eight`), reads whole. A hyphen after anything else
/// (`2-`, a lone `-`) keeps its space.
fn joined_words(text: &str) -> String {
    let mut joined = String::new();
    for word in text.split_whitespace() {
        let split = joined
            .strip_suffix('-')
            .is_some_and(|before| before.ends_with(|c: char| c.is_ascii_lowercase()));
        if !joined.is_empty() && !split {
            joined.push(' ');
        }
        joined.push_str(word);
    }
    joined
}

/// What is wrong with the count of scenarios the document `name`, whose
/// text is `text`, states, for a boot test that runs `total` scenarios of
/// which `faults` are fault scenarios: the counts must be there in words,
/// the total and the table's rows once as `There are <total> scenarios: the
/// <rows> rows of the table`, and the fault scenarios as `the <faults>
/// fault scenarios` wherever it is stated. The text is read as
/// [`joined_words`] gives it.
pub fn count_problems(name: &str, text: &str, total: usize, faults: usize) -> Vec<String> {
    let text = joined_words(text);
    let mut problems = Vec::new();
    let say = |n: usize| words(n).unwrap_or_else(|| n.to_string());
    let rows = total.saturating_sub(faults);
    let totals = stated(&text, "There are ", " scenarios: the ");
    match totals[..] {
        [] => problems.push(format!(
            "{name} states no count of scenarios as {TOTAL_FORM}"
        )),
        [said] => {
            if said != say(total) {
                problems.push(format!(
                    "{name} says there are {said} scenarios; the boot test runs {total} ({})",
                    say(total)
                ));
            }
            let before = format!("There are {said} scenarios: the ");
            let row_counts = stated(&text, &before, " rows of the table");
            match row_counts.first() {
                None => {
                    let after = text.split_once(&before).map_or("", |(_, after)| after);
                    let found: Vec<&str> = after.split(' ').take(FOUND_WORDS).collect();
                    problems.push(format!(
                        "{name} states no count of the table's rows after \"{before}\" in \
                         words; it has \"{}\"",
                        found.join(" ")
                    ));
                }
                Some(&said) if said != say(rows) => problems.push(format!(
                    "{name} says the table has {said} rows; the boot test runs {rows} ({}) \
                     scenarios besides the fault scenarios",
                    say(rows)
                )),
                Some(_) => {}
            }
        }
        _ => problems.push(format!(
            "{name} states the count of scenarios {} times as {TOTAL_FORM}; once is enough",
            totals.len()
        )),
    }
    let mut fault_counts = stated(&text, "the ", " fault scenarios");
    fault_counts.sort_unstable();
    fault_counts.dedup();
    if fault_counts.is_empty() {
        problems.push(format!(
            "{name} states no count of fault scenarios as {FAULTS_FORM}"
        ));
    }
    for said in fault_counts {
        if said != say(faults) {
            problems.push(format!(
                "{name} says there are {said} fault scenarios; the boot test runs {faults} ({})",
                say(faults)
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scenario's figures, from `(figure, bytes)` pairs.
    fn figures(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
        pairs.iter().map(|&(f, v)| (f.to_string(), v)).collect()
    }

    /// Three scenarios that print all four figures, two of them alike, one
    /// that prints only the first two, and one that prints none.
    fn sample() -> Measured {
        let all = |acpi, timer| {
            figures(&[
                ("PHYSICAL MAP", 13136),
                ("ACPI", acpi),
                ("TIMER", timer),
                ("PCI WALK", 17464),
            ])
        };
        let mut measured = Measured::new();
        measured.insert("good".into(), all(13304, 11648));
        measured.insert("large-memory".into(), all(13304, 11648));
        measured.insert("screen-scroll".into(), all(13400, 11744));
        measured.insert(
            "no-clock".into(),
            figures(&[("PHYSICAL MAP", 13136), ("ACPI", 13304)]),
        );
        measured.insert("missing-file".into(), BTreeMap::new());
        measured
    }

    const SAMPLE: &str = "\
PHYSICAL MAP stack: 13136
PHYSICAL MAP stack deepest: 13136 in 4 scenarios; 11440 under the bound of 24576
ACPI stack: 13304
ACPI stack in screen-scroll: 13400
ACPI stack deepest: 13400 in screen-scroll; 11176 under the bound of 24576
TIMER stack: 11648
TIMER stack in screen-scroll: 11744
TIMER stack deepest: 11744 in screen-scroll; 4640 under the bound of 16384
PCI WALK stack: 17464
PCI WALK stack deepest: 17464 in good, large-memory, screen-scroll; 15304 under the bound of 32768
scenario good: all
scenario large-memory: all
scenario missing-file: none
scenario no-clock: PHYSICAL MAP, ACPI
scenario screen-scroll: all
";

    #[test]
    fn stack_figures_are_read_from_the_four_lines_only() {
        let lines = [
            "BISMUTH BOOT OK",
            "BISMUTH KERNEL JUMP entry=0xffffffff80001040 stack=0xffffffff80000000 handoff=0x1",
            "BISMUTH PHYSICAL MAP base=0xffff800000000000 reach=256MiB",
            "BISMUTH KERNEL PHYSICAL MAP blocks=128 tables=2 reach=256MiB frame=65093 stack=13136",
            "BISMUTH KERNEL ACPI processors=1 more=0 skipped=0 stack=13304",
            "BISMUTH KERNEL TIMER clock=hpet ticks=10 elapsed=100279us stack=11648",
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 in-use=9 stack=17464",
            "BISMUTH KERNEL SCREEN width=1280 replayed=2103 lost=0",
        ];
        assert_eq!(
            stack_figures(&lines),
            figures(&[
                ("PHYSICAL MAP", 13136),
                ("ACPI", 13304),
                ("TIMER", 11648),
                ("PCI WALK", 17464),
            ])
        );
        assert!(stack_figures(&lines[..3]).is_empty());
    }

    #[test]
    fn the_common_value_is_stated_once_and_the_others_by_scenario() {
        assert_eq!(format(&sample()), SAMPLE);
    }

    #[test]
    fn a_tie_makes_the_smaller_value_the_common_one() {
        let mut measured = Measured::new();
        measured.insert("a".into(), figures(&[("ACPI", 20)]));
        measured.insert("b".into(), figures(&[("ACPI", 10)]));
        assert_eq!(
            format(&measured),
            "ACPI stack: 10\n\
             ACPI stack in a: 20\n\
             ACPI stack deepest: 20 in a; 24556 under the bound of 24576\n\
             scenario a: ACPI\n\
             scenario b: ACPI\n"
        );
    }

    #[test]
    fn the_common_value_is_the_most_shared_even_when_another_is_smaller() {
        // As `mcfg-refused`'s walk, with no bus to map, is far shallower.
        let mut measured = Measured::new();
        measured.insert("a".into(), figures(&[("PCI WALK", 17464)]));
        measured.insert("b".into(), figures(&[("PCI WALK", 17464)]));
        measured.insert("c".into(), figures(&[("PCI WALK", 6680)]));
        assert!(
            format(&measured).starts_with(
                "PCI WALK stack: 17464\n\
                 PCI WALK stack in c: 6680\n\
                 PCI WALK stack deepest: 17464 in a, b; 15304 under the bound of 32768\n"
            ),
            "{}",
            format(&measured)
        );
    }

    #[test]
    fn the_snapshot_of_the_same_figures_compares_equal() {
        assert_eq!(compare(SAMPLE, &sample()), None);
        assert_eq!(compare(&SAMPLE.replace('\n', "\r\n"), &sample()), None);
    }

    #[test]
    fn a_figure_moved_in_one_scenario_is_named_with_how_much() {
        let mut measured = sample();
        measured
            .get_mut("screen-scroll")
            .unwrap()
            .insert("TIMER".into(), 11776);
        let report = compare(SAMPLE, &measured).expect("a difference");
        assert_eq!(
            report,
            "TIMER stack in screen-scroll: 11744 in snapshots/stack.txt, 11776 now (+32)\n"
        );
        // A figure that left the common value is named.
        let mut measured = sample();
        measured
            .get_mut("good")
            .unwrap()
            .insert("ACPI".into(), 13320);
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "ACPI stack in good: 13304 in snapshots/stack.txt, 13320 now (+16)\n"
        );
        // A figure that took the common value is named too.
        let mut measured = sample();
        measured
            .get_mut("screen-scroll")
            .unwrap()
            .insert("ACPI".into(), 13304);
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "ACPI stack in screen-scroll: 13400 in snapshots/stack.txt, 13304 now (-96)\n"
        );
    }

    #[test]
    fn a_figure_edited_by_hand_in_the_snapshot_is_named() {
        let edited = SAMPLE.replace(
            "ACPI stack in screen-scroll: 13400",
            "ACPI stack in screen-scroll: 13401",
        );
        assert_eq!(
            compare(&edited, &sample()).expect("a difference"),
            "ACPI stack in screen-scroll: 13401 in snapshots/stack.txt, 13400 now (-1)\n"
        );
        let edited = SAMPLE.replace("TIMER stack: 11648", "TIMER stack: 11650");
        assert_eq!(
            compare(&edited, &sample()).expect("a difference"),
            "TIMER stack, the value most scenarios share: 11650 in snapshots/stack.txt, \
             11648 now (-2)\n\
             TIMER stack in screen-scroll: 11744 in snapshots/stack.txt and now: it did not \
             move\n"
        );
    }

    #[test]
    fn a_shared_value_that_moved_is_one_line_and_what_moved_with_it_is_not_named() {
        // `kernel_main`'s frame grew by 16 bytes: every figure moves by 16,
        // the ones that differ from the shared value too.
        let mut measured = sample();
        for figures in measured.values_mut() {
            for value in figures.values_mut() {
                *value += 16;
            }
        }
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "PHYSICAL MAP stack, the value most scenarios share: 13136 in snapshots/stack.txt, \
             13152 now (+16)\n\
             ACPI stack, the value most scenarios share: 13304 in snapshots/stack.txt, \
             13320 now (+16)\n\
             TIMER stack, the value most scenarios share: 11648 in snapshots/stack.txt, \
             11664 now (+16)\n\
             PCI WALK stack, the value most scenarios share: 17464 in snapshots/stack.txt, \
             17480 now (+16)\n"
        );
    }

    #[test]
    fn a_differing_figure_that_stayed_while_the_shared_value_moved_is_named() {
        let mut measured = sample();
        for scenario in ["good", "large-memory"] {
            measured
                .get_mut(scenario)
                .unwrap()
                .insert("TIMER".into(), 11664);
        }
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "TIMER stack, the value most scenarios share: 11648 in snapshots/stack.txt, \
             11664 now (+16)\n\
             TIMER stack in screen-scroll: 11744 in snapshots/stack.txt and now: it did not \
             move\n"
        );
    }

    #[test]
    fn a_figure_left_at_the_shared_value_that_moved_is_named() {
        // The ACPI figure moves by 16 in every scenario but large-memory.
        let mut measured = sample();
        for (scenario, value) in [
            ("good", 13320),
            ("no-clock", 13320),
            ("screen-scroll", 13416),
        ] {
            measured
                .get_mut(scenario)
                .unwrap()
                .insert("ACPI".into(), value);
        }
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "ACPI stack, the value most scenarios share: 13304 in snapshots/stack.txt, \
             13320 now (+16)\n\
             ACPI stack in large-memory: 13304 in snapshots/stack.txt and now: it did not \
             move\n"
        );
    }

    #[test]
    fn a_figure_that_moved_otherwise_than_the_shared_value_is_named_with_its_own_move() {
        // The shared value moves by 16; screen-scroll's figure by 32 and
        // no-clock's by 16 down, joining nothing.
        let mut measured = sample();
        for (scenario, value) in [
            ("good", 13320),
            ("large-memory", 13320),
            ("no-clock", 13288),
            ("screen-scroll", 13432),
        ] {
            measured
                .get_mut(scenario)
                .unwrap()
                .insert("ACPI".into(), value);
        }
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "ACPI stack, the value most scenarios share: 13304 in snapshots/stack.txt, \
             13320 now (+16)\n\
             ACPI stack in no-clock: 13304 in snapshots/stack.txt, 13288 now (-16)\n\
             ACPI stack in screen-scroll: 13400 in snapshots/stack.txt, 13432 now (+32)\n"
        );
    }

    #[test]
    fn the_most_shared_value_changing_names_what_did_not_move_with_it() {
        // Two of three TIMER figures go to screen-scroll's value, which
        // stays: the shared value is now that one.
        let mut measured = sample();
        measured
            .get_mut("good")
            .unwrap()
            .insert("TIMER".into(), 11744);
        measured
            .get_mut("large-memory")
            .unwrap()
            .insert("TIMER".into(), 11744);
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "TIMER stack, the value most scenarios share: 11648 in snapshots/stack.txt, \
             11744 now (+96)\n\
             TIMER stack in screen-scroll: 11744 in snapshots/stack.txt and now: it did not \
             move\n"
        );
        // One joining the shared value while it stays is named with its move.
        let mut measured = sample();
        measured
            .get_mut("screen-scroll")
            .unwrap()
            .insert("TIMER".into(), 11648);
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "TIMER stack in screen-scroll: 11744 in snapshots/stack.txt, 11648 now (-96)\n"
        );
    }

    #[test]
    fn a_scenario_added_or_removed_is_named() {
        let mut measured = sample();
        measured.insert("new-one".into(), figures(&[("ACPI", 13304)]));
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "scenario new-one: run now, not in snapshots/stack.txt\n"
        );
        let mut measured = sample();
        measured.remove("no-clock");
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "scenario no-clock: in snapshots/stack.txt, not run now\n"
        );
    }

    #[test]
    fn a_figure_a_scenario_stopped_or_started_printing_is_named() {
        let mut measured = sample();
        measured.get_mut("no-clock").unwrap().remove("ACPI");
        measured
            .get_mut("missing-file")
            .unwrap()
            .insert("TIMER".into(), 11648);
        assert_eq!(
            compare(SAMPLE, &measured).expect("a difference"),
            "ACPI stack in no-clock: 13304 in snapshots/stack.txt, not printed now\n\
             TIMER stack in missing-file: not in snapshots/stack.txt, 11648 now\n"
        );
    }

    #[test]
    fn any_other_difference_is_shown_line_by_line() {
        let edited = SAMPLE.replace("11176 under", "11175 under");
        assert_eq!(
            compare(&edited, &sample()).expect("a difference"),
            "- ACPI stack deepest: 13400 in screen-scroll; 11175 under the bound of 24576\n\
             + ACPI stack deepest: 13400 in screen-scroll; 11176 under the bound of 24576\n"
        );
        assert!(compare("", &sample()).is_some());
    }

    /// The figures of `sample` with one moved, so they differ from SAMPLE.
    fn moved_sample() -> Measured {
        let mut measured = sample();
        measured
            .get_mut("good")
            .unwrap()
            .insert("ACPI".into(), 13320);
        measured
    }

    /// Every state reading the file can give: missing, unreadable, the
    /// snapshot of `sample`, and other text.
    fn every_stored() -> [Stored; 4] {
        [
            Stored::Missing,
            Stored::Unreadable("stream did not contain valid UTF-8".into()),
            Stored::Text(SAMPLE.into()),
            Stored::Text("anything".into()),
        ]
    }

    #[test]
    fn a_failed_scenario_means_nothing_is_compared_or_written() {
        let failed = Outcome::Fail(
            "boot scenarios failed: no-clock; the stack figures were neither compared nor \
             stored"
                .into(),
        );
        for update in [false, true] {
            for stored in every_stored() {
                for measured in [sample(), moved_sample()] {
                    assert_eq!(
                        after_run(&["no-clock"], &measured, update, &stored),
                        failed,
                        "update {update}, stored {stored:?}"
                    );
                }
            }
        }
        assert_eq!(
            after_run(&["a", "b"], &sample(), true, &Stored::Text(SAMPLE.into())),
            Outcome::Fail(
                "boot scenarios failed: a, b; the stack figures were neither compared nor \
                 stored"
                    .into()
            )
        );
    }

    #[test]
    fn update_with_every_scenario_passed_writes_whatever_was_read() {
        // The stored one unchanged, and an unreadable one, are written too.
        for stored in every_stored() {
            assert_eq!(
                after_run(&[], &sample(), true, &stored),
                Outcome::Write(SAMPLE.into()),
                "{stored:?}"
            );
        }
    }

    #[test]
    fn a_plain_run_never_writes() {
        assert_eq!(
            after_run(&[], &sample(), false, &Stored::Text(SAMPLE.into())),
            Outcome::Matches
        );
        assert_eq!(
            after_run(&[], &moved_sample(), false, &Stored::Text(SAMPLE.into())),
            Outcome::Fail(
                "the stack figures differ from snapshots/stack.txt:\n\
                 ACPI stack in good: 13304 in snapshots/stack.txt, 13320 now (+16)\n\
                 If the change is intended, run `cargo xtask test --update`, commit \
                 snapshots/stack.txt and say in the pull request why each figure moved"
                    .into()
            )
        );
        for stored in every_stored() {
            assert!(
                !matches!(after_run(&[], &sample(), false, &stored), Outcome::Write(_)),
                "{stored:?}"
            );
        }
    }

    #[test]
    fn a_plain_run_without_a_snapshot_says_to_make_one() {
        assert_eq!(
            after_run(&[], &sample(), false, &Stored::Missing),
            Outcome::Fail(
                "there is no snapshots/stack.txt: run `cargo xtask test --update` to create it"
                    .into()
            )
        );
    }

    #[test]
    fn a_plain_run_with_an_unreadable_snapshot_says_why() {
        assert_eq!(
            after_run(&[], &sample(), false, &every_stored()[1]),
            Outcome::Fail(
                "could not read snapshots/stack.txt: stream did not contain valid UTF-8; \
                 `cargo xtask test --update` writes it anew"
                    .into()
            )
        );
    }

    #[test]
    fn counts_are_written_in_words() {
        let cases = [
            (0, "zero"),
            (1, "one"),
            (12, "twelve"),
            (19, "nineteen"),
            (20, "twenty"),
            (38, "thirty-eight"),
            (50, "fifty"),
            (90, "ninety"),
            (99, "ninety-nine"),
        ];
        for (n, text) in cases {
            assert_eq!(words(n).as_deref(), Some(text), "{n}");
        }
        assert_eq!(words(100), None);
    }

    const STATED: &str = "There are fifty\nscenarios: the thirty-eight rows of the table in \
                          `docs/boot.md`, and the twelve fault\n  scenarios after it.";

    #[test]
    fn a_count_that_matches_is_no_problem() {
        assert!(count_problems("doc", STATED, 50, 12).is_empty());
    }

    #[test]
    fn only_a_hyphen_after_a_lowercase_letter_joins_the_next_word() {
        assert_eq!(
            joined_words("the thirty-\n   eight rows"),
            "the thirty-eight rows"
        );
        assert_eq!(
            joined_words("the thirty- eight rows"),
            "the thirty-eight rows"
        );
        assert_eq!(joined_words("a\n\n b\tc"), "a b c");
        assert_eq!(joined_words("page 2-\n3"), "page 2- 3");
        assert_eq!(joined_words("A-\nb"), "A- b");
        assert_eq!(joined_words("x -\ny"), "x - y");
        assert_eq!(joined_words("-\ny"), "- y");
    }

    #[test]
    fn a_number_word_split_at_its_hyphen_is_read_whole() {
        let split = "There are fifty scenarios: the thirty-\n  eight rows of the table, and \
                     the twelve fault scenarios.";
        assert!(count_problems("doc", split, 50, 12).is_empty());
        // A dash between words is not a split number.
        let dash = format!("{STATED} A list - the fault scenarios.");
        assert!(count_problems("doc", &dash, 50, 12).is_empty());
    }

    #[test]
    fn rows_not_stated_as_a_count_say_what_was_found() {
        let text = "There are fifty scenarios: the 38 rows of the table, and the twelve fault \
                    scenarios.";
        assert_eq!(
            count_problems("doc", text, 50, 12),
            [
                "doc states no count of the table's rows after \"There are fifty scenarios: \
                 the \" in words; it has \"38 rows of the table, and the\""
            ]
        );
    }

    #[test]
    fn a_count_that_differs_is_named() {
        assert_eq!(
            count_problems("doc", STATED, 51, 12),
            [
                "doc says there are fifty scenarios; the boot test runs 51 (fifty-one)",
                "doc says the table has thirty-eight rows; the boot test runs 39 \
                 (thirty-nine) scenarios besides the fault scenarios"
            ]
        );
        assert_eq!(
            count_problems("doc", STATED, 50, 13),
            [
                "doc says the table has thirty-eight rows; the boot test runs 37 \
                 (thirty-seven) scenarios besides the fault scenarios",
                "doc says there are twelve fault scenarios; the boot test runs 13 (thirteen)"
            ]
        );
    }

    #[test]
    fn a_count_missing_or_stated_twice_is_named() {
        assert_eq!(
            count_problems("doc", "Fifty scenarios, below.", 50, 12),
            [
                "doc states no count of scenarios as \"There are <n> scenarios: the <n> rows \
                 of the table\"",
                "doc states no count of fault scenarios as \"the <n> fault scenarios\""
            ]
        );
        let twice = format!("{STATED} {STATED}");
        assert_eq!(
            count_problems("doc", &twice, 50, 12),
            [
                "doc states the count of scenarios 2 times as \"There are <n> scenarios: the \
                 <n> rows of the table\"; once is enough"
            ]
        );
    }
}
