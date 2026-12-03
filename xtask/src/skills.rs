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
///   start of a line after indentation, with nonblank text between the bold markers on that line,
///   numbered from 1 without a gap under each heading; a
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
    let mut open: Option<&str> = None;
    let close = |open: &mut Option<&str>, problems: &mut Vec<String>| {
        if let Some(number) = open.take() {
            problems.push(format!("step {number} has no `*Check:*` line"));
        }
    };
    let mut fence: Option<(u8, usize)> = None;
    let mut outside_fences = Vec::new();
    for line in &lines {
        let trimmed = line.trim_start();
        let marker = trimmed.as_bytes().first().copied();
        let run = trimmed
            .bytes()
            .take_while(|byte| Some(*byte) == marker)
            .count();
        if let Some((delimiter, length)) = fence {
            outside_fences.push("");
            if marker == Some(delimiter) && run >= length && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if matches!(marker, Some(b'`' | b'~')) && run >= 3 {
            outside_fences.push("");
            fence = Some((marker.unwrap(), run));
            continue;
        }
        outside_fences.push(*line);
        if line.starts_with('#') {
            close(&mut open, &mut problems);
            expected = 1;
            continue;
        }
        let line = trimmed;
        let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 && line[digits..].starts_with(". ") {
            close(&mut open, &mut problems);
            let number = &line[..digits];
            let title = line[digits..]
                .strip_prefix(". **")
                .and_then(|rest| rest.split_once("**"));
            if title.is_none_or(|(text, _)| text.trim().is_empty()) {
                problems.push(format!(
                    "step {number} is not written `{number}. **<what>.**`"
                ));
            }
            if let Ok(value) = number.parse::<usize>()
                && let Some(next) = value.checked_add(1)
            {
                if value != expected {
                    problems.push(format!("step {value} comes where step {expected} should"));
                }
                expected = next;
            } else {
                // Keep the previous expectation so a bad number cannot reset the sequence.
                problems.push(format!(
                    "step {number} is too large to number the next step"
                ));
            }
            steps += 1;
            open = Some(number);
        } else if line.trim_start().starts_with("*Check:*") {
            open = None;
        }
    }
    close(&mut open, &mut problems);
    if fence.is_some() {
        problems.push("has an unterminated fenced code block".into());
    }
    if steps == 0 {
        problems.push("has no numbered steps".into());
    }
    let table: Vec<&str> = outside_fences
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

fn procedure(body: &str) -> String {
    format!(
        "---\nname: x\ndescription: Do x.\n---\n{body}\n## When a step fails\n\n| Situation | Do this |\n|---|---|\n| It fails | Stop |\n"
    )
}

#[test]
fn step_titles_need_nonblank_text_and_a_closing_pair_on_the_step_line() {
    for title in [
        "**One.",
        "**One.\n   continued**",
        "****",
        "** \t **",
        "**** more **bold**",
    ] {
        let body = format!("   1. {title}\n   *Check:* done.");
        assert_eq!(
            shape_problems("x", &procedure(&body)),
            ["step 1 is not written `1. **<what>.**`"],
            "{title:?}"
        );
    }
    // A malformed title still counts as a step and needs its own check.
    assert_eq!(
        shape_problems("x", &procedure("3. **Open\n4. **Next**\n*Check:* done.")),
        [
            "step 3 is not written `3. **<what>.**`",
            "step 3 comes where step 1 should",
            "step 3 has no `*Check:*` line",
        ]
    );
}

#[test]
fn step_titles_allow_prose_and_varied_punctuation_outside_fences() {
    let body = "1. **One:** Do this **first**.\n*Check:* done.\n\
                ~~~text\n2. **Open\n~~~\n\
                \t2. **Next**\n*Check:* done.";
    assert_eq!(shape_problems("x", &procedure(body)), Vec::<String>::new());
}

#[test]
fn the_largest_step_number_does_not_wrap_or_advance_the_sequence() {
    let max = usize::MAX;
    let body = format!(
        "1. **Start**\n*Check:* ok.\n  {max}. **Too far**\n*Check:* ok.\n\
         2. **Continue**\n*Check:* ok."
    );
    assert_eq!(
        shape_problems("x", &procedure(&body)),
        [format!("step {max} is too large to number the next step")]
    );
}

#[test]
fn oversized_step_numbers_keep_their_digits_and_other_diagnostics() {
    let digits = format!("00{}0", usize::MAX);
    let body = format!(
        "1. **Start**\n*Check:* ok.\n\t{digits}. **Open\n\
         3. **Gap**\n*Check:* ok.\n4. **Next**\n*Check:* ok.\n\
         ## Again\n1. **Restart**\n*Check:* ok."
    );
    assert_eq!(
        shape_problems("x", &procedure(&body)),
        [
            format!("step {digits} is not written `{digits}. **<what>.**`"),
            format!("step {digits} is too large to number the next step"),
            format!("step {digits} has no `*Check:*` line"),
            "step 3 comes where step 2 should".to_string(),
        ]
    );
}

#[test]
fn large_step_numbers_inside_fences_are_ignored() {
    for fence in ["```", "~~~"] {
        let body = format!(
            "{fence}\n{}. **Open\n{fence}\n1. **Start**\n*Check:* ok.",
            usize::MAX
        );
        assert!(shape_problems("x", &procedure(&body)).is_empty());
    }
}

#[test]
fn indented_steps_are_checked() {
    for indent in [" ", "   ", "\t"] {
        assert_eq!(
            shape_problems(
                "x",
                &procedure(&format!(
                    "{indent}1. **One.**\n *Check:* done.\n{indent}2. **Two.**\n *Check:* done."
                ))
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            shape_problems(
                "x",
                &procedure(&format!("1. **One.**\n *Check:* done.\n{indent}3. Three."))
            ),
            [
                "step 3 is not written `3. **<what>.**`",
                "step 3 comes where step 2 should",
                "step 3 has no `*Check:*` line"
            ]
        );
    }
}

#[test]
fn fences_skip_steps_headings_and_checks() {
    for (opener, closer) in [
        ("```sh", "```"),
        ("~~~sh", "~~~"),
        ("  ````", "  ````` \t"),
        ("\t~~~~text", "~~~~~"),
    ] {
        let body = format!(
            "1. **One.**\n{opener}\n# comment\n9. not a step\n*Check:* not a check\n{closer}\n"
        );
        assert_eq!(
            shape_problems("x", &procedure(&body)),
            ["step 1 has no `*Check:*` line"],
            "{opener}"
        );
        assert_eq!(
            shape_problems(
                "x",
                &procedure(&format!(
                    "{body}*Check:* done.\n2. **Two.**\n*Check:* done."
                ))
            ),
            Vec::<String>::new(),
            "{opener}"
        );
    }
}

#[test]
fn fence_closers_must_match() {
    for (opener, false_closer, closer) in [
        ("````", "```", "````"),
        ("~~~~", "~~~", "~~~~"),
        ("```", "~~~", "```"),
        ("~~~", "```", "~~~"),
        ("```", "```text", "```"),
        ("~~~", "~~~text", "~~~"),
    ] {
        let body = format!(
            "1. **One.**\n*Check:* done.\n{opener}\n{false_closer}\n9. not a step\n{closer}\n2. **Two.**\n*Check:* done."
        );
        assert_eq!(
            shape_problems("x", &procedure(&body)),
            Vec::<String>::new(),
            "{opener} / {false_closer}"
        );
    }
}

#[test]
fn unterminated_fences_are_reported() {
    for opener in ["```", "~~~"] {
        let text = format!(
            "{}{opener}\n2. hidden\n",
            procedure("1. **One.**\n*Check:* done.")
        );
        assert_eq!(
            shape_problems("x", &text),
            ["has an unterminated fenced code block"],
            "{opener}"
        );
    }
}

#[test]
fn short_delimiters_and_other_characters_are_not_fences() {
    for text in ["`", "``", "~", "~~", "---", "___", "aaa"] {
        assert_eq!(
            shape_problems(
                "x",
                &procedure(&format!("{text}\n1. **One.**\n*Check:* done."))
            ),
            Vec::<String>::new(),
            "{text}"
        );
    }
}

#[test]
fn fenced_tables_do_not_satisfy_the_failure_section() {
    let table_problem = "has no `## When a step fails` table headed `| Situation | Do this |` with rows of two cells";
    for delimiter in ["```", "~~~"] {
        let text = procedure("1. **One.**\n*Check:* done.");
        let fenced = text.replace(
            "## When a step fails",
            &format!("{delimiter}\n## When a step fails"),
        );
        assert_eq!(
            shape_problems("x", &format!("{fenced}{delimiter}\n")),
            [table_problem]
        );
        let text = procedure(&format!(
            "1. **One.**\n*Check:* done.\n{delimiter}\n## When a step fails\n| invalid |\n{delimiter}"
        ));
        assert_eq!(shape_problems("x", &text), Vec::<String>::new());
        let text = procedure("1. **One.**\n*Check:* done.").replace(
            "| It fails | Stop |",
            &format!("{delimiter}\n| It fails | Stop |\n{delimiter}"),
        );
        assert_eq!(shape_problems("x", &text), [table_problem]);
    }
}
