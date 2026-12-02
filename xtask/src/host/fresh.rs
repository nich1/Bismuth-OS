//! Follow new runs of this repository's two pull-request workflows on one head.
use super::{FIRST_CHECK_LIMIT, Gh, POLL_INTERVAL, WAIT_LIMIT, strings};
use crate::Result;
use std::time::{Duration, Instant};

const WORKFLOWS: [(&str, &str); 2] = [
    ("CI", ".github/workflows/ci.yml"),
    ("Text checks", ".github/workflows/text.yml"),
];
const PR_FIELDS: &str = "[.url, .headRefOid] | @tsv";
// Count before filtering: a full first page can hide other runs on this head.
const RUN_FIELDS: &str = r#".total_count, (.workflow_runs[] | [.id,.path,.run_number,.status,.conclusion,.event,.head_sha,(.pull_requests | map(.number | if type == "number" then tostring else "invalid" end) | join(","))] | @tsv)"#;

struct Pull {
    url: String,
    repo: String,
    number: String,
    sha: String,
}

fn read_pull(arg: Option<&str>, gh: &mut impl FnMut(&[String]) -> Result<String>) -> Result<Pull> {
    let mut args = strings(&["pr", "view"]);
    args.extend(arg.map(str::to_owned));
    args.extend(strings(&["--json", "url,headRefOid", "--jq", PR_FIELDS]));
    let output = gh(&args)?;
    let invalid = || "unexpected pull request URL or head from gh".to_owned();
    let (url, sha) = output
        .trim_end_matches(['\r', '\n'])
        .split_once('\t')
        .ok_or_else(invalid)?;
    let path = url
        .strip_prefix("https://github.com/")
        .ok_or_else(invalid)?;
    let (repo, number) = path.rsplit_once("/pull/").ok_or_else(invalid)?;
    let (owner, name) = repo.split_once('/').ok_or_else(invalid)?;
    for part in [owner, name] {
        if part.is_empty()
            || matches!(part, "." | "..")
            || !part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(invalid());
        }
    }
    if !crate::is_number(number) || sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    Ok(Pull {
        url: url.into(),
        repo: repo.into(),
        number: number.into(),
        sha: sha.into(),
    })
}

struct Run {
    id: u64,
    sequence: u64,
    workflow: usize,
    status: String,
    conclusion: String,
}

fn inventory(pull: &Pull, gh: &mut impl FnMut(&[String]) -> Result<String>) -> Result<Vec<Run>> {
    let endpoint = format!(
        "repos/{}/actions/runs?event=pull_request&head_sha={}&per_page=100",
        pull.repo, pull.sha
    );
    let output = gh(&strings(&[
        "api",
        &endpoint,
        "--hostname",
        "github.com",
        "--jq",
        RUN_FIELDS,
    ]))?;
    let mut lines = output.lines();
    let count: usize = lines
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("missing workflow run count")?;
    if lines.clone().count() != count {
        return Err(format!(
            "incomplete workflow inventory: expected {count} rows, received {}",
            lines.count()
        ));
    }
    let mut runs = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut generations = std::collections::BTreeSet::new();
    for line in lines {
        let fields: Vec<_> = line.split('\t').collect();
        let [id, path, sequence, status, conclusion, event, sha, pulls] = fields[..] else {
            return Err("malformed workflow run row".into());
        };
        let positive = |s: &str| {
            s.parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("invalid workflow run identity")
        };
        let id = positive(id)?;
        if !ids.insert(id) {
            return Err(format!("duplicate workflow run {id}"));
        }
        let Some(workflow) = WORKFLOWS.iter().position(|(_, p)| *p == path) else {
            continue;
        };
        // An empty list has no association. Every member of a nonempty list must
        // be a positive decimal PR number, including members after the target.
        let mut members = pulls.split(',');
        if !pulls.is_empty()
            && !members.clone().all(|member| {
                member
                    .parse::<std::num::NonZeroU64>()
                    .is_ok_and(|n| n.to_string() == member)
            })
        {
            return Err(format!("invalid pull request association for run {id}"));
        }
        if event != "pull_request" || sha != pull.sha || !members.any(|n| n == pull.number) {
            continue;
        }
        let sequence = positive(sequence)?;
        if !generations.insert((workflow, sequence)) {
            return Err(format!("duplicate workflow generation for run {id}"));
        }
        match (status, conclusion) {
            ("completed", "") => return Err(format!("missing conclusion for run {id}")),
            ("completed", _)
            | ("queued" | "requested" | "waiting" | "pending" | "in_progress", "") => {}
            _ => return Err(format!("unexpected workflow run state for {id}")),
        }
        runs.push(Run {
            id,
            sequence,
            workflow,
            status: status.into(),
            conclusion: conclusion.into(),
        });
    }
    Ok(runs)
}

fn wait(
    number: Option<&str>,
    mut gh: impl FnMut(&[String]) -> Result<String>,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(),
    mut report: impl FnMut(&str),
) -> Result<()> {
    let pull = read_pull(number, &mut gh)?;
    if number.is_some_and(|n| n != pull.number) {
        return Err("gh returned another pull request".into());
    }
    let check_head = |gh: &mut _| -> Result<()> {
        let current = read_pull(Some(&pull.url), gh)?;
        if current.url == pull.url && current.sha == pull.sha {
            Ok(())
        } else {
            Err("pull request or head changed during fresh wait".into())
        }
    };
    let baseline = inventory(&pull, &mut gh)?;
    let mut last = [0; 2];
    let mut baseline_ids = [0; 2];
    for (index, (name, _)) in WORKFLOWS.iter().enumerate() {
        let matching = baseline.iter().filter(|r| r.workflow == index);
        if matching.clone().any(|r| r.status != "completed") {
            return Err(format!("{name} baseline still running"));
        }
        let latest = matching
            .max_by_key(|r| r.sequence)
            .ok_or_else(|| format!("missing {name} baseline"))?;
        if latest.conclusion != "success" {
            return Err(format!(
                "{name} baseline run {} ended with {}",
                latest.id, latest.conclusion
            ));
        }
        baseline_ids[index] = latest.id;
        last[index] = latest.sequence;
    }
    check_head(&mut gh)?;
    report(&format!(
        "baseline captured for {} at {}: CI run {}, Text checks run {}; waiting for new runs",
        pull.url, pull.sha, baseline_ids[0], baseline_ids[1]
    ));
    let start = elapsed();
    let mut selected = [None; 2];
    loop {
        let runs = inventory(&pull, &mut gh)?;
        check_head(&mut gh)?;
        let time = elapsed().saturating_sub(start);
        let discovering = selected.contains(&None);
        let mut states = Vec::new();
        let mut finished = true;
        for (index, (name, _)) in WORKFLOWS.iter().enumerate() {
            let mut matching = runs.iter().filter(|r| r.workflow == index);
            let chosen = if let Some((id, sequence)) = selected[index] {
                Some(
                    matching
                        .find(|r| r.id == id && r.sequence == sequence)
                        .ok_or_else(|| {
                            format!("{name} run {id} disappeared or changed generation")
                        })?,
                )
            } else {
                matching
                    .filter(|r| {
                        r.sequence > last[index] && !baseline.iter().any(|old| old.id == r.id)
                    })
                    .min_by_key(|r| r.sequence)
            };
            if let Some(run) = chosen {
                if selected[index].is_none() {
                    report(&format!("discovered {name} run {}", run.id));
                }
                selected[index] = Some((run.id, run.sequence));
                states.push(format!(
                    "{name} run {} {} {}",
                    run.id, run.status, run.conclusion
                ));
                if run.status == "completed" && run.conclusion != "success" {
                    return Err(format!(
                        "{name} run {} ended with {}",
                        run.id, run.conclusion
                    ));
                }
                finished &= run.status == "completed";
            } else {
                states.push(format!("{name} missing"));
                finished = false;
            }
        }
        let states = states.join(", ");
        if discovering && time >= FIRST_CHECK_LIMIT {
            return Err(format!("fresh run discovery timed out: {states}"));
        }
        if time >= WAIT_LIMIT {
            return Err(format!("fresh run completion timed out: {states}"));
        }
        if finished {
            report(&states);
            return Ok(());
        }
        pause();
    }
}

pub(crate) fn run(number: Option<&str>) -> Result<()> {
    let gh = Gh::new()?;
    let start = Instant::now();
    wait(
        number,
        |args| {
            let output = gh.output(args)?;
            if !output.status.success() {
                return Err(format!(
                    "gh {} failed: {}",
                    args[0],
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            String::from_utf8(output.stdout).map_err(|_| "invalid UTF-8 from gh".into())
        },
        || start.elapsed(),
        || std::thread::sleep(POLL_INTERVAL),
        |line| eprintln!("{line}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const URL: &str = "https://github.com/a/b/pull/19";

    fn row(path: &str, id: u64, sequence: u64, state: &str, conclusion: &str) -> String {
        format!(
            "{id}\t.github/workflows/{path}.yml\t{sequence}\t{state}\t{conclusion}\tpull_request\t{SHA}\t19"
        )
    }

    fn old() -> Vec<String> {
        vec![
            row("ci", 10, 1, "completed", "success"),
            row("text", 11, 1, "completed", "success"),
        ]
    }

    fn page(rows: &[String]) -> String {
        format!("{}\n{}", rows.len(), rows.join("\n"))
    }

    // Exercise the same read, baseline signal, polling and head recheck as the real command.
    fn exercise(
        pages: &[String],
        move_on_read: usize,
        tick: Duration,
    ) -> (Result<()>, Vec<String>) {
        let mut pages = pages.iter();
        let mut pr_reads = 0;
        let mut messages = Vec::new();
        let elapsed = std::cell::Cell::new(FIRST_CHECK_LIMIT);
        let result = wait(
            Some("19"),
            |args| {
                if args[0] == "pr" {
                    pr_reads += 1;
                    assert_eq!(args[2], if pr_reads == 1 { "19" } else { URL });
                    let sha = if pr_reads == move_on_read {
                        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    } else {
                        SHA
                    };
                    return Ok(format!("{URL}\t{sha}"));
                }
                assert_eq!(args[0], "api");
                assert_eq!(&args[2..], ["--hostname", "github.com", "--jq", RUN_FIELDS]);
                assert_eq!(
                    args[1],
                    format!(
                        "repos/a/b/actions/runs?event=pull_request&head_sha={SHA}&per_page=100"
                    )
                );
                Ok(pages.next().expect("unexpected inventory read").clone())
            },
            || elapsed.get(),
            || elapsed.set(elapsed.get() + tick),
            |line| messages.push(line.to_string()),
        );
        (result, messages)
    }

    #[test]
    fn previously_passing_pair_does_not_complete_a_fresh_wait() {
        for added in [None, Some(("ci", 12)), Some(("text", 13))] {
            let base = page(&old());
            let mut rows = old();
            if let Some((path, id)) = added {
                rows.push(row(path, id, 2, "completed", "success"));
            }
            let update = page(&rows);
            let (result, messages) =
                exercise(&[base, update.clone(), update], 0, FIRST_CHECK_LIMIT);
            assert!(messages[0].contains("baseline captured"));
            let reason = result.unwrap_err();
            for (path, name) in [("ci", "CI"), ("text", "Text checks")] {
                if let Some((_, id)) = added.filter(|(p, _)| *p == path) {
                    assert!(reason.contains(&id.to_string()), "{reason}");
                } else {
                    assert!(reason.contains(name), "{reason}");
                }
            }
        }
    }

    #[test]
    fn requires_complete_successful_baseline_and_inventory() {
        let mut invalid = vec![
            page(&old()[..1]),
            page(&old()[1..]),
            page(&old()).replacen("2\n", "101\n", 1),
            "bogus".into(),
        ];
        for (state, conclusion) in [
            ("queued", ""),
            ("completed", "failure"),
            ("completed", ""),
            ("unknown", "success"),
        ] {
            invalid.push(page(&[
                old()[0].clone(),
                row("text", 12, 2, state, conclusion),
            ]));
        }
        invalid.push(page(&[
            old()[0].clone(),
            row("text", 8, 1, "queued", ""),
            row("text", 12, 2, "completed", "success"),
        ]));
        for baseline in invalid {
            let (result, messages) = exercise(&[baseline], 0, Duration::ZERO);
            assert!(result.is_err());
            assert!(messages.is_empty());
        }
    }

    #[test]
    fn accepts_only_two_new_successful_runs() {
        for pending in [false, true] {
            let mut rows = old();
            rows.push(row("ci", 12, 2, "completed", "success"));
            let mut pages = vec![page(&rows[..2])];
            if pending {
                pages.push(page(&rows));
                rows.push(row("text", 13, 2, "in_progress", ""));
                pages.push(page(&rows));
                rows.pop();
            }
            rows.push(row("text", 13, 2, "completed", "success"));
            pages.push(page(&rows));
            let (result, messages) = exercise(&pages, 0, POLL_INTERVAL);
            result.unwrap();
            assert!(
                messages
                    .last()
                    .unwrap()
                    .contains("CI run 12 completed success, Text checks run 13 completed success")
            );
        }
    }

    #[test]
    fn rejects_unrelated_runs_changed_head_and_unsuccessful_completion() {
        let base = page(&old());
        let fresh = row("text", 13, 2, "completed", "success");
        for changed in [
            fresh.replace(SHA, &"b".repeat(40)),
            fresh.replace("\t19", "\t119"),
            fresh.replace("pull_request", "push"),
            fresh.replace("text.yml", "other.yml"),
        ] {
            let with_other = page(&[
                old()[0].clone(),
                old()[1].clone(),
                row("ci", 12, 2, "completed", "success"),
                changed,
            ]);
            assert!(
                exercise(
                    &[base.clone(), with_other.clone(), with_other],
                    0,
                    FIRST_CHECK_LIMIT
                )
                .0
                .unwrap_err()
                .contains("Text checks")
            );
        }
        for end in ["failure", "cancelled", "skipped"] {
            let update = page(&[
                row("ci", 12, 2, "completed", "success"),
                row("text", 13, 2, "completed", end),
            ]);
            assert!(
                exercise(&[base.clone(), update], 0, Duration::ZERO)
                    .0
                    .unwrap_err()
                    .contains(end)
            );
        }
        let both = page(&[row("ci", 12, 2, "completed", "success"), fresh]);
        assert!(
            exercise(&[base, both], 3, Duration::ZERO)
                .0
                .unwrap_err()
                .contains("changed")
        );
    }

    #[test]
    fn malformed_identity_state_or_duplicate_generation_is_an_error() {
        let good = row("ci", 10, 1, "completed", "success");
        for bad in [
            "short".into(),
            good.replace("10\t", "0\t"),
            good.replace("\t1\t", "\t0\t"),
            good.replace("completed\tsuccess", "queued\tsuccess"),
            row("ci", 10, 2, "completed", "success"),
            row("ci", 12, 1, "completed", "success"),
        ] {
            let (result, messages) = exercise(
                &[page(&[good.clone(), old()[1].clone(), bad])],
                0,
                Duration::ZERO,
            );
            assert!(result.is_err());
            assert!(messages.is_empty());
        }
        for output in [
            format!("http://github.com/a/b/pull/19\t{SHA}"),
            format!("https://github.com/a/../pull/19\t{SHA}"),
            format!("https://github.com/a/b/c/pull/19\t{SHA}"),
            format!("https://github.com//b/pull/19\t{SHA}"),
            format!("https://github.com/a/b/pull/x\t{SHA}"),
            format!("{URL}\t{}", "1".repeat(39)),
            format!("{URL}\t{}", "g".repeat(40)),
        ] {
            assert!(read_pull(None, &mut |_| Ok(output.clone())).is_err());
        }
    }

    #[test]
    fn baseline_uses_latest_success_and_fresh_identity_and_sequence() {
        let mut rows = old();
        rows.push(row("ci", 7, 3, "completed", "success"));
        rows.push(row("ci", 4, 2, "completed", "failure"));
        let baseline = page(&rows);
        let update = page(&[
            row("ci", 10, 4, "completed", "success"),
            row("ci", 20, 3, "completed", "success"),
            row("text", 13, 2, "completed", "success"),
        ]);
        let (result, messages) =
            exercise(&[baseline, update.clone(), update], 0, FIRST_CHECK_LIMIT);
        assert!(result.unwrap_err().contains("CI missing"));
        assert!(messages[0].contains("CI run 7") && messages[0].contains("Text checks run 11"));
    }

    #[test]
    fn refuses_a_different_explicit_pull_and_propagates_read_errors() {
        let prime = || format!("{URL}\t{SHA}");
        assert!(
            wait(
                Some("20"),
                |_| Ok(prime()),
                || Duration::ZERO,
                || panic!(),
                |_| panic!()
            )
            .unwrap_err()
            .contains("another pull")
        );
        assert_eq!(
            wait(
                None,
                |_| Err("denied".into()),
                || Duration::ZERO,
                || panic!(),
                |_| panic!()
            ),
            Err("denied".into())
        );
    }

    #[test]
    fn bounds_completion_and_keeps_the_chosen_run() {
        let base = page(&old());
        let pending = page(&[
            row("ci", 12, 2, "in_progress", ""),
            row("text", 13, 2, "completed", "success"),
        ]);
        let (result, _) = exercise(
            &[base.clone(), pending.clone(), pending.clone()],
            0,
            WAIT_LIMIT,
        );
        assert!(result.unwrap_err().contains("completion"));
        let replacement = page(&[
            row("ci", 14, 3, "completed", "success"),
            row("text", 13, 2, "completed", "success"),
        ]);
        assert!(
            exercise(&[base, pending, replacement], 0, POLL_INTERVAL)
                .0
                .unwrap_err()
                .contains("12")
        );
    }
    #[test]
    fn rejects_malformed_members_even_when_the_target_is_present() {
        let fresh = |members: &str| {
            page(&[
                row("ci", 12, 2, "completed", "success"),
                row("text", 13, 2, "completed", "success").replace("\t19", &format!("\t{members}")),
            ])
        };
        for bad in [
            "19,null",
            "19,",
            "0,19",
            "+1,19",
            "19,01",
            "18446744073709551616,19",
        ] {
            let result = exercise(&[page(&old()), fresh(bad)], 0, Duration::ZERO).0;
            assert!(
                result.unwrap_err().contains("pull request association"),
                "{bad}"
            );
        }
        let no_association = fresh("");
        assert!(
            exercise(
                &[page(&old()), no_association.clone(), no_association],
                0,
                FIRST_CHECK_LIMIT
            )
            .0
            .unwrap_err()
            .contains("Text checks missing")
        );
        exercise(&[page(&old()), fresh("5,19,28")], 0, Duration::ZERO)
            .0
            .unwrap();
    }

    #[test]
    fn rejects_a_changed_generation_of_the_selected_run() {
        for changed in [1, 3] {
            let text = row("text", 13, 2, "completed", "success");
            let pending = page(&[row("ci", 12, 2, "queued", ""), text.clone()]);
            let completed = page(&[row("ci", 12, changed, "completed", "success"), text]);
            let reason = exercise(&[page(&old()), pending, completed], 0, Duration::ZERO)
                .0
                .unwrap_err();
            assert!(
                reason.contains("CI run 12") && reason.contains("generation"),
                "{reason}"
            );
        }
    }
}
