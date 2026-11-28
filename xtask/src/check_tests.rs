//! Tests of what `cargo xtask check` runs and prints: its list of steps
//! against the workspace, a step that panics or fails with several lines,
//! how `BISMUTH_REQUIRE_QEMU` is read, and the lines a passing boot
//! scenario prints.

use crate::{Action, Scenario, Step, Stop, check_steps, qemu_required, run_steps, seen_lines};

/// The packages of the workspace in `Cargo.toml`, as `(folder, package
/// name, built for the development machine)`: the members, their names from
/// their own `Cargo.toml`, and whether `default-members` lists them.
fn workspace_packages() -> Vec<(String, String, bool)> {
    let root = crate::root();
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    };
    let manifest = read("Cargo.toml");
    let list = |key: &str| -> Vec<String> {
        let line = manifest
            .lines()
            .find(|line| line.starts_with(&format!("{key} = [")))
            .unwrap_or_else(|| panic!("Cargo.toml has no one-line `{key}`"));
        line.split('"')
            .skip(1)
            .step_by(2)
            .map(String::from)
            .collect()
    };
    let host = list("default-members");
    list("members")
        .into_iter()
        .map(|folder| {
            let own = read(&format!("{folder}/Cargo.toml"));
            let name = own
                .lines()
                .find_map(|line| line.strip_prefix("name = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or_else(|| panic!("{folder}/Cargo.toml has no name"))
                .to_string();
            let on_host = host.contains(&folder);
            (folder, name, on_host)
        })
        .collect()
}

/// The steps `check` runs, as their names and, for a `cargo` step, its
/// arguments.
fn planned() -> Vec<(&'static str, Option<Vec<&'static str>>)> {
    check_steps()
        .into_iter()
        .map(|(name, action)| match action {
            Action::Cargo(args) => (name, Some(args)),
            Action::Run(_) => (name, None),
        })
        .collect()
}

/// What is wrong with the steps `steps`, for the workspace `packages`.
fn plan_problems(
    steps: &[(&'static str, Option<Vec<&'static str>>)],
    packages: &[(String, String, bool)],
) -> Vec<String> {
    let mut problems = Vec::new();
    let names: Vec<&str> = steps.iter().map(|(name, _)| *name).collect();
    // The steps that are not `cargo` runs, in the order they must come.
    let own: Vec<&str> = steps
        .iter()
        .filter(|(_, args)| args.is_none())
        .map(|(name, _)| *name)
        .collect();
    let wanted = [
        "map",
        "footprint",
        "kernel file",
        "reproducible kernel file",
        "boot test",
    ];
    if own != wanted {
        problems.push(format!("the steps of its own are {own:?}, not {wanted:?}"));
    }
    if names.first() != Some(&"map") || names.last() != Some(&"boot test") {
        problems.push("the map check must come first and the boot test last".into());
    }
    for (at, name) in names.iter().enumerate() {
        if names[..at].contains(name) {
            problems.push(format!("two steps are named {name:?}"));
        }
    }
    let cargo: Vec<(&str, &Vec<&str>)> = steps
        .iter()
        .filter_map(|(name, args)| args.as_ref().map(|args| (*name, args)))
        .collect();
    if !cargo
        .iter()
        .any(|(_, args)| args[..] == ["fmt", "--all", "--check"])
    {
        problems.push("no step runs `cargo fmt --all --check`".into());
    }
    let has = |args: &[&str], flag: &str| args.contains(&flag);
    let package = |args: &[&str]| -> Option<String> {
        let at = args.iter().position(|arg| *arg == "--package")?;
        args.get(at + 1).map(|name| name.to_string())
    };
    for (name, args) in &cargo {
        if args.first() == Some(&"clippy") && !args.ends_with(&["--", "-D", "warnings"]) {
            problems.push(format!("{name:?} does not end with `-- -D warnings`"));
        }
    }
    for (folder, package_name, on_host) in packages {
        let mine: Vec<&Vec<&str>> = cargo
            .iter()
            .filter(|(_, args)| package(args).as_deref() == Some(package_name.as_str()))
            .map(|(_, args)| *args)
            .collect();
        let lints: Vec<&&Vec<&str>> = mine
            .iter()
            .filter(|args| args.first() == Some(&"clippy"))
            .collect();
        let tests = mine.iter().any(|args| args.first() == Some(&"test"));
        if *on_host {
            if !tests {
                problems.push(format!("no step runs the unit tests of {folder}"));
            }
            if !lints.iter().any(|args| has(args, "--all-targets")) {
                problems.push(format!("no step lints {folder} with --all-targets"));
            }
        } else {
            // Built only for their own targets: linted as built, plain and
            // with the feature the boot test builds them with.
            for features in [false, true] {
                let found = lints
                    .iter()
                    .any(|args| has(args, "--target") && has(args, "qemu-exit") == features);
                if !found {
                    let with = if features { " with qemu-exit" } else { "" };
                    problems.push(format!("no step lints {folder} for its target{with}"));
                }
            }
        }
    }
    for (name, args) in &cargo {
        let known = package(args).is_none_or(|wanted| {
            packages
                .iter()
                .any(|(_, package_name, _)| *package_name == wanted)
        });
        if !known {
            problems.push(format!("{name:?} names a package not in the workspace"));
        }
    }
    problems
}

#[test]
fn the_check_runs_every_step_the_workspace_needs() {
    let packages = workspace_packages();
    assert!(packages.len() > 2, "{packages:?}");
    assert_eq!(plan_problems(&planned(), &packages), Vec::<String>::new());
}

#[test]
fn a_missing_or_weakened_step_is_reported() {
    let packages = workspace_packages();
    let real = planned();
    let without = |gone: &str| -> Vec<_> {
        real.iter()
            .filter(|(name, _)| *name != gone)
            .cloned()
            .collect()
    };
    let problems = |steps: &[_]| plan_problems(steps, &packages).join("\n");
    assert!(problems(&without("lints (pci)")).contains("no step lints pci with --all-targets"));
    assert!(problems(&without("unit tests (elf)")).contains("no step runs the unit tests of elf"));
    assert!(problems(&without("format")).contains("no step runs `cargo fmt --all --check`"));
    assert!(problems(&without("footprint")).contains("the steps of its own are"));
    assert!(problems(&without("boot test")).contains("the boot test last"));
    assert!(
        problems(&without("lints (kernel, qemu-exit)"))
            .contains("no step lints kernel for its target with qemu-exit")
    );
    // `-D warnings` taken off one lint step.
    let mut weakened = real.clone();
    let (_, args) = weakened
        .iter_mut()
        .find(|(name, _)| *name == "lints (xtask)")
        .expect("lints (xtask)");
    let args = args.as_mut().expect("a cargo step");
    args.truncate(args.len() - 2);
    assert!(problems(&weakened).contains("\"lints (xtask)\" does not end with `-- -D warnings`"));
    // `--all-targets` taken off the lints of a package built here.
    let mut narrowed = real.clone();
    for (name, args) in &mut narrowed {
        if *name == "lints (xtask)" {
            args.as_mut()
                .expect("a cargo step")
                .retain(|arg| *arg != "--all-targets");
        }
    }
    assert!(problems(&narrowed).contains("no step lints xtask with --all-targets"));
    // A package added to the workspace with no steps of its own.
    let mut more = packages.clone();
    more.push(("fresh".into(), "bismuth-fresh".into(), true));
    let found = plan_problems(&real, &more).join("\n");
    assert!(
        found.contains("no step runs the unit tests of fresh"),
        "{found}"
    );
}

/// What a step returns.
type Outcome = std::result::Result<String, Stop>;

/// Runs the step runner on `steps`, returning the lines and the exit code.
fn run(steps: Vec<Step>, require_qemu: bool) -> (Vec<String>, u8) {
    let mut lines = Vec::new();
    let code = run_steps(steps, require_qemu, &mut |line| {
        lines.push(line.to_string())
    });
    (lines, code)
}

#[test]
fn a_step_that_panics_fails_the_check_with_a_verdict() {
    let steps: Vec<Step> = vec![
        ("a", Action::Run(Box::new(|| Ok(String::new())))),
        (
            "b",
            Action::Run(Box::new(|| -> Outcome { panic!("index out of range") })),
        ),
        (
            "c",
            Action::Run(Box::new(|| -> Outcome { unreachable!("c ran") })),
        ),
    ];
    let (lines, code) = run(steps, false);
    assert_eq!(
        lines,
        [
            "check: a: ok",
            "check: b: FAILED: panicked: index out of range",
            "check FAILED at b"
        ]
    );
    assert_eq!(code, 1);
}

#[test]
fn every_line_of_a_failure_reason_starts_with_check() {
    let steps: Vec<Step> = vec![(
        "footprint",
        Action::Run(Box::new(|| {
            Err(Stop::Failed("it differs:\n- a: 1\n+ a: 2\n".into()))
        })),
    )];
    let (lines, code) = run(steps, false);
    assert_eq!(
        lines,
        [
            "check: footprint: FAILED: it differs:",
            "check: footprint: - a: 1",
            "check: footprint: + a: 2",
            "check FAILED at footprint"
        ]
    );
    assert_eq!(code, 1);
}

#[test]
fn bismuth_require_qemu_is_set_by_any_value_but_empty_and_0() {
    for (value, required) in [
        (None, false),
        (Some(""), false),
        (Some("0"), false),
        (Some("1"), true),
        (Some("true"), true),
        // Not a way to turn it off: anything else counts as set.
        (Some("false"), true),
        (Some("00"), true),
        (Some(" 0"), true),
    ] {
        assert_eq!(qemu_required(value), required, "{value:?}");
    }
}

#[test]
fn a_passing_scenario_shows_the_lines_the_boot_printed() {
    let mut scenario = Scenario::new("seen", None, "PLACED wp=?".to_string(), 65);
    scenario.lines.push("LEFT n=[1..=512] u=[u:1..=100]".into());
    scenario.lines.push("MEMORY u=[=u]".into());
    let serial = "noise\r\nBISMUTH BOOT OK\r\nPLACED wp=1\r\nLEFT n=97 u=42\r\nMEMORY u=42\r\n";
    assert_eq!(
        seen_lines(&scenario.lines, serial),
        Ok(vec![
            "BISMUTH BOOT OK",
            "PLACED wp=1",
            "LEFT n=97 u=42",
            "MEMORY u=42"
        ])
    );
    assert_eq!(
        seen_lines(&scenario.lines, "BISMUTH BOOT OK\nPLACED wp=2\n"),
        Err("serial output did not contain \"PLACED wp=?\" in order".to_string())
    );
}
