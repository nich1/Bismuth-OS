//! Keeps the procedures in `.claude/skills/` in the shape the workflow
//! relies on: a front matter naming the skill and saying when to use it,
//! numbered steps that each end in a check, and a table of what to do when
//! a step fails.

use std::fs;

/// The folder the skills live in, one folder each with a `SKILL.md`.
const SKILLS: &str = ".claude/skills";

/// What is wrong with the shape of the skill `folder`, whose `SKILL.md` is
/// `text`:
///
/// - it starts with a front matter of `name: <folder>` and a
///   `description:`, between `---` lines;
/// - it has at least one numbered step, written `<n>. **<what>.**` at the
///   start of a line, numbered from 1 without a gap under each heading; a
///   line that starts `<n>. ` is a step, and one not written that way is
///   reported;
/// - every step has a line that starts with `*Check:*`, after its
///   indentation, before the next step or heading;
/// - a line inside a fenced code block is none of these: a `#` there is a
///   comment, not a heading;
/// - it has a `## When a step fails` section that is a table headed
///   `| Situation | Do this |`, with at least one row of two cells.
fn shape_problems(folder: &str, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let name = format!("name: {folder}");
    if lines.first() != Some(&"---")
        || lines.get(1) != Some(&name.as_str())
        || !lines
            .get(2)
            .is_some_and(|line| line.starts_with("description: "))
        || lines.get(3) != Some(&"---")
    {
        problems.push(format!(
            "does not start with a front matter of `{name}` and a `description:`"
        ));
    }
    let (mut steps, mut expected) = (0, 1);
    // The step whose check has not been seen yet.
    let mut open: Option<usize> = None;
    let close = |open: &mut Option<usize>, problems: &mut Vec<String>| {
        if let Some(number) = open.take() {
            problems.push(format!("step {number} has no `*Check:*` line"));
        }
    };
    let mut in_fence = false;
    for line in &lines {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if line.starts_with('#') {
            close(&mut open, &mut problems);
            expected = 1;
            continue;
        }
        let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 && line[digits..].starts_with(". ") {
            close(&mut open, &mut problems);
            let number: usize = line[..digits].parse().unwrap_or(0);
            if !line[digits..].starts_with(". **") {
                problems.push(format!(
                    "step {number} is not written `{number}. **<what>.**`"
                ));
            }
            if number != expected {
                problems.push(format!("step {number} comes where step {expected} should"));
            }
            expected = number + 1;
            steps += 1;
            open = Some(number);
        } else if line.trim_start().starts_with("*Check:*") {
            open = None;
        }
    }
    close(&mut open, &mut problems);
    if steps == 0 {
        problems.push("has no numbered steps".into());
    }
    let table: Vec<&str> = lines
        .iter()
        .skip_while(|line| **line != "## When a step fails")
        .skip(1)
        .skip_while(|line| line.is_empty())
        .take_while(|line| line.starts_with('|'))
        .copied()
        .collect();
    let rows = table.get(2..).unwrap_or(&[]);
    if table.first() != Some(&"| Situation | Do this |")
        || table.get(1) != Some(&"|---|---|")
        || rows.is_empty()
        || rows.iter().any(|row| row.matches('|').count() != 3)
    {
        problems.push(
            "has no `## When a step fails` table headed `| Situation | Do this |` with rows of \
             two cells"
                .into(),
        );
    }
    problems
}

#[test]
fn every_skill_keeps_its_shape() {
    let dir = crate::root().join(SKILLS);
    let mut problems = Vec::new();
    let mut found = 0;
    for entry in fs::read_dir(&dir).expect("the skills folder lists") {
        let entry = entry.expect("an entry");
        let folder = entry.file_name().to_string_lossy().into_owned();
        let text = fs::read_to_string(entry.path().join("SKILL.md"))
            .unwrap_or_else(|error| panic!("{SKILLS}/{folder}/SKILL.md: {error}"));
        found += 1;
        for problem in shape_problems(&folder, &text) {
            problems.push(format!("{SKILLS}/{folder}/SKILL.md {problem}"));
        }
    }
    assert!(found >= 5, "only {found} skills found in {SKILLS}");
    assert!(problems.is_empty(), "\n  {}", problems.join("\n  "));
}

#[test]
fn a_skill_out_of_shape_is_reported() {
    let good = "---\nname: x\ndescription: Do x.\n---\n\n# X\n\n1. **One.** Do it.\n   \
                *Check:* done.\n\n2. **Two.**\n   *Check:* done.\n\n## Again\n\n1. **Again.**\n   \
                *Check:* done.\n\n## When a step fails\n\n| Situation | Do this |\n|---|---|\n\
                | It fails | Stop |\n";
    assert_eq!(shape_problems("x", good), Vec::<String>::new());
    let broken = |from: &str, to: &str| shape_problems("x", &good.replacen(from, to, 1));
    assert_eq!(
        broken("name: x", "name: y"),
        ["does not start with a front matter of `name: x` and a `description:`"]
    );
    assert_eq!(
        broken("   *Check:* done.\n\n2.", "\n2."),
        ["step 1 has no `*Check:*` line"]
    );
    assert_eq!(
        broken("   *Check:* done.\n\n## When", "\n## When"),
        ["step 1 has no `*Check:*` line"]
    );
    assert_eq!(
        broken("2. **Two.**", "3. **Two.**"),
        ["step 3 comes where step 2 should"]
    );
    let table = "has no `## When a step fails` table headed `| Situation | Do this |` with rows \
                 of two cells";
    assert_eq!(broken("| It fails | Stop |\n", ""), [table]);
    assert_eq!(broken("| It fails | Stop |", "| It fails |"), [table]);
    assert_eq!(broken("## When a step fails", "## Failures"), [table]);
    // `*Check:*` in the middle of a line is prose, not the step's check.
    assert_eq!(
        broken(
            "   *Check:* done.\n\n2.",
            "   It has no *Check:* line.\n\n2."
        ),
        ["step 1 has no `*Check:*` line"]
    );
    // A step written without bold is still a step, and is reported.
    assert_eq!(
        broken("2. **Two.**", "2. Two."),
        ["step 2 is not written `2. **<what>.**`"]
    );
    assert_eq!(
        broken("2. **Two.**\n   *Check:* done.\n", "2. Two.\n"),
        [
            "step 2 is not written `2. **<what>.**`",
            "step 2 has no `*Check:*` line"
        ]
    );
    // A `#` comment in a fenced code block is not a heading, and nothing
    // in the block counts as a step or a check.
    let fenced =
        "1. **One.** Do it.\n\n```sh\n# a comment\n2. not a step\n*Check:* not a check\n```\n";
    assert_eq!(broken("1. **One.** Do it.\n", fenced), Vec::<String>::new());
    assert_eq!(
        broken("1. **One.** Do it.\n   *Check:* done.\n", fenced),
        ["step 1 has no `*Check:*` line"]
    );
    let none = "---\nname: x\ndescription: Do x.\n---\n\n## When a step fails\n\n\
                | Situation | Do this |\n|---|---|\n| a | b |\n";
    assert_eq!(shape_problems("x", none), ["has no numbered steps"]);
}
