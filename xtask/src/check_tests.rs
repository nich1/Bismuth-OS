//! Tests of what `cargo xtask check` runs and prints: its list of steps
//! against the workspace and the shape each kind of step must have, which
//! code each of its own rules runs, a step that panics or fails with
//! several lines, what its panic hook does, how `BISMUTH_REQUIRE_QEMU` is
//! read, and the lines a passing boot scenario prints.

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::{
    Action, Children, Outcome, RULES, Rule, Rules, Runnable, Scenario, Step, Stop, check_map,
    check_panic, check_steps, qemu_required, run_rule, run_steps, runnable, seen_lines,
};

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

/// The target each package that is not built for the development machine
/// is built for, written here apart from the constants `check` and the
/// build use, so that a step given the wrong one is seen.
const OWN_TARGETS: [(&str, &str); 2] = [
    ("boot", "x86_64-unknown-uefi"),
    ("kernel", "x86_64-unknown-none"),
];

/// Every `cargo` argument list a step may have, for the workspace
/// `packages`, or why one cannot be made: formatting; for a package built
/// here, its unit tests and its lints of all targets; for one built for its
/// own target, its lints for that target, plain and with `qemu-exit`. Each
/// lint denies warnings.
fn step_shapes(packages: &[(String, String, bool)]) -> (Vec<Vec<String>>, Vec<String>) {
    let words = |words: &[&str]| -> Vec<String> { words.iter().map(|w| w.to_string()).collect() };
    let mut shapes = vec![words(&["fmt", "--all", "--check"])];
    let mut problems = Vec::new();
    let deny = ["--", "-D", "warnings"];
    for (folder, package, on_host) in packages {
        let package = package.as_str();
        if *on_host {
            shapes.push(words(&["test", "--package", package]));
            shapes.push(words(
                &[
                    &["clippy", "--package", package, "--all-targets"][..],
                    &deny,
                ]
                .concat(),
            ));
            continue;
        }
        let Some((_, target)) = OWN_TARGETS.iter().find(|(known, _)| known == folder) else {
            problems.push(format!("no target is known for {folder}"));
            continue;
        };
        let lints = ["clippy", "--package", package, "--target", target];
        shapes.push(words(&[&lints[..], &deny].concat()));
        shapes.push(words(
            &[&lints[..], &["--features", "qemu-exit"], &deny].concat(),
        ));
    }
    (shapes, problems)
}

/// What is wrong with the steps `steps`, for the workspace `packages`.
fn plan_problems(steps: &[Step], packages: &[(String, String, bool)]) -> Vec<String> {
    let mut problems = Vec::new();
    let names: Vec<&str> = steps.iter().map(|(name, _)| *name).collect();
    // The steps that are not `cargo` runs, each with the rule it runs, in
    // the order they must come.
    let own: Vec<(&str, Rule)> = steps
        .iter()
        .filter_map(|(name, action)| match action {
            Action::Own(rule) => Some((*name, *rule)),
            Action::Cargo(_) => None,
        })
        .collect();
    let wanted = [
        ("map", Rule::Map),
        ("footprint", Rule::Footprint),
        ("kernel file", Rule::KernelFile),
        ("reproducible kernel file", Rule::ReproducibleKernelFile),
        ("boot test", Rule::BootTest),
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
        .filter_map(|(name, action)| match action {
            Action::Cargo(args) => Some((*name, args)),
            Action::Own(_) => None,
        })
        .collect();
    let (shapes, unknown) = step_shapes(packages);
    problems.extend(unknown);
    for (name, args) in &cargo {
        if !shapes.iter().any(|shape| shape == *args) {
            problems.push(format!(
                "{name:?} runs `cargo {}`, which is not the shape of any step",
                args.join(" ")
            ));
        }
    }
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
    assert_eq!(
        plan_problems(&check_steps(), &packages),
        Vec::<String>::new()
    );
}

#[test]
fn a_missing_or_weakened_step_is_reported() {
    let packages = workspace_packages();
    let real = check_steps();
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
    let args = cargo_args(&mut weakened, "lints (xtask)");
    args.truncate(args.len() - 2);
    assert!(problems(&weakened).contains("\"lints (xtask)\" does not end with `-- -D warnings`"));
    // `--all-targets` taken off the lints of a package built here.
    let mut narrowed = real.clone();
    cargo_args(&mut narrowed, "lints (xtask)").retain(|arg| *arg != "--all-targets");
    assert!(problems(&narrowed).contains("no step lints xtask with --all-targets"));
    // A package added to the workspace with no steps of its own.
    let mut more = packages.clone();
    more.push(("fresh".into(), "bismuth-fresh".into(), true));
    let found = plan_problems(&real, &more).join("\n");
    assert!(
        found.contains("no step runs the unit tests of fresh"),
        "{found}"
    );
    // One built for a target of its own that this file does not know.
    let mut more = packages.clone();
    more.push(("fresh".into(), "bismuth-fresh".into(), false));
    let found = plan_problems(&real, &more).join("\n");
    assert!(found.contains("no target is known for fresh"), "{found}");
}

/// The arguments of the `cargo` step `name` in `steps`.
fn cargo_args<'s>(steps: &'s mut [Step], name: &str) -> &'s mut Vec<&'static str> {
    match steps.iter_mut().find(|(step, _)| *step == name) {
        Some((_, Action::Cargo(args))) => args,
        _ => panic!("no cargo step {name:?}"),
    }
}

/// What is wrong with `check`'s steps once `change` is made to the
/// arguments of the step `name`.
fn changed(name: &str, change: &dyn Fn(&mut Vec<&'static str>)) -> Vec<String> {
    let mut steps = check_steps();
    change(cargo_args(&mut steps, name));
    plan_problems(&steps, &workspace_packages())
}

#[test]
fn a_test_step_that_does_not_run_the_tests_is_reported() {
    assert_eq!(
        changed("unit tests (elf)", &|args| args.push("--no-run")),
        [
            "\"unit tests (elf)\" runs `cargo test --package bismuth-elf --no-run`, which is not \
          the shape of any step"
        ]
    );
    // Nor one that lets a lint through.
    let problems = changed("lints (gpt)", &|args| args.extend(["-A", "dead_code"])).join("\n");
    assert!(
        problems.contains("is not the shape of any step"),
        "{problems}"
    );
}

#[test]
fn the_kernel_linted_for_another_target_is_reported() {
    let boot_target = |args: &mut Vec<&'static str>| {
        let at = args
            .iter()
            .position(|arg| *arg == "--target")
            .expect("--target")
            + 1;
        args[at] = "x86_64-unknown-uefi";
    };
    for name in ["lints (kernel)", "lints (kernel, qemu-exit)"] {
        let problems = changed(name, &boot_target).join("\n");
        assert!(
            problems.contains(&format!(
                "{name:?} runs `cargo clippy --package bismuth-kernel --target \
                 x86_64-unknown-uefi"
            )),
            "{problems}"
        );
    }
}

#[test]
fn an_own_step_that_runs_another_rule_is_reported() {
    let packages = workspace_packages();
    let mut steps = check_steps();
    let (_, action) = steps
        .iter_mut()
        .find(|(name, _)| *name == "kernel file")
        .expect("the kernel file step");
    *action = Action::Own(Rule::Footprint);
    let problems = plan_problems(&steps, &packages).join("\n");
    assert!(
        problems.contains("(\"kernel file\", Footprint)"),
        "{problems}"
    );
}

/// Rules that each say which of them ran: the map finds 7 paths, the
/// reproducible kernel file gives a note, the others fail with their name
/// (the boot test also with whether it was asked to store its figures),
/// and QEMU is found.
const FAKE_RULES: Rules = Rules {
    map: || Ok(7),
    footprint: || Err("footprint ran".into()),
    kernel_file: || Err("kernel file ran".into()),
    reproducible_kernel_file: || Ok("same bytes".into()),
    look_for_qemu: || Ok(PathBuf::from("qemu")),
    boot_test: |update| Err(format!("boot test ran, update {update}")),
};

#[test]
fn each_rule_runs_its_own_code() {
    let failed = |reason: &str| Err(Stop::Failed(reason.into()));
    for (rule, outcome) in [
        (Rule::Map, Ok("7 paths".to_string())),
        (Rule::Footprint, failed("footprint ran")),
        (Rule::KernelFile, failed("kernel file ran")),
        (Rule::ReproducibleKernelFile, Ok("same bytes".to_string())),
        (Rule::BootTest, failed("boot test ran, update false")),
    ] {
        assert_eq!(run_rule(rule, &FAKE_RULES), outcome, "{rule:?}");
        // And so does the step made from it.
        let (_, run) = runnable("step", Action::Own(rule), FAKE_RULES);
        assert_eq!(run(), outcome, "{rule:?}");
    }
    // Without QEMU, the boot test does not run.
    let no_qemu = Rules {
        look_for_qemu: || Err("looked here".into()),
        boot_test: |_| panic!("the boot test ran without QEMU"),
        ..FAKE_RULES
    };
    assert_eq!(
        run_rule(Rule::BootTest, &no_qemu),
        Err(Stop::QemuMissing("looked here".into()))
    );
}

#[test]
fn the_map_rule_is_the_feature_map_check() {
    let expected = check_map()
        .map(|count| format!("{count} paths"))
        .map_err(Stop::Failed);
    assert_eq!(run_rule(Rule::Map, &RULES), expected);
}

#[test]
fn the_map_rule_checks_private_files_and_propagates_input_errors() {
    use crate::MAP_INPUTS;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = std::env::temp_dir().join(format!(
        "bismuth-map-rule-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let directory = Directory(root.clone());
    fs::create_dir(root.join("docs")).unwrap();
    fs::create_dir(root.join("tools")).unwrap();
    let map = root.join("docs/map.md");
    let check = |listing| {
        MAP_INPUTS.set(Some((root.clone(), listing)));
        let result = check_map();
        assert!(MAP_INPUTS.take().is_none());
        result
    };
    // The map is read before the repository listing is needed.
    let missing = check(Err("listing failed".into())).unwrap_err();
    assert!(
        missing.starts_with("could not read docs/map.md:"),
        "{missing}"
    );
    fs::write(&map, "| Commands | `tools/a.sh`, `tools/b.sh` |\n").unwrap();
    assert_eq!(
        check(Err("listing failed".into())),
        Err("listing failed".into())
    );

    fs::write(root.join("tools/a.sh"), "").unwrap();
    let files = vec!["tools/a.sh".to_string(), "tools/b.sh".to_string()];
    assert_eq!(
        check(Ok(files.clone())),
        Err("docs/map.md names paths that do not exist: tools/b.sh".into())
    );
    fs::write(root.join("tools/b.sh"), "").unwrap();
    MAP_INPUTS.set(Some((root.clone(), Ok(files.clone()))));
    std::thread::spawn(|| assert!(MAP_INPUTS.take().is_none()))
        .join()
        .unwrap();
    assert_eq!(check_map(), Ok(2));
    assert!(MAP_INPUTS.take().is_none());

    fs::write(root.join("tools/c.sh"), "").unwrap();
    let mut unlisted = files;
    unlisted.push("tools/c.sh".into());
    assert_eq!(
        check(Ok(unlisted)),
        Err("docs/map.md does not name tools/c.sh; add a row for each, or name it in the row of the part it belongs to".into())
    );
    drop(directory);
    assert!(!root.exists());
}

#[test]
fn each_rule_is_bound_to_the_function_it_must_run() {
    assert_rule_bindings(RULES);
}

fn assert_rule_bindings(rules: Rules) {
    use crate::{boot_scenarios, check_kernel, check_reproducible, check_snapshot, look_for_qemu};
    use std::ptr::fn_addr_eq;
    // Compared by address, so the slow ones need not run. A function
    // with another body, a closure among them, has another address.
    let problems: Vec<&str> = [
        ("map", fn_addr_eq(rules.map, check_map as fn() -> _)),
        (
            "footprint",
            fn_addr_eq(rules.footprint, check_snapshot as fn() -> _),
        ),
        (
            "kernel file",
            fn_addr_eq(rules.kernel_file, check_kernel as fn() -> _),
        ),
        (
            "reproducible kernel file",
            fn_addr_eq(
                rules.reproducible_kernel_file,
                check_reproducible as fn() -> _,
            ),
        ),
        (
            "look for QEMU",
            fn_addr_eq(rules.look_for_qemu, look_for_qemu as fn() -> _),
        ),
        (
            "boot test",
            fn_addr_eq(rules.boot_test, boot_scenarios as fn(bool) -> _),
        ),
    ]
    .into_iter()
    .filter(|(_, bound)| !bound)
    .map(|(name, _)| name)
    .collect();
    assert!(
        problems.is_empty(),
        "rules runs other code for {problems:?}"
    );
}

/// Runs the step runner on `steps`, returning the lines and the exit code.
fn run(steps: Vec<Runnable>, require_qemu: bool) -> (Vec<String>, u8) {
    let mut lines = Vec::new();
    let current = Mutex::new("");
    let code = run_steps(steps, require_qemu, &current, &mut |line| {
        lines.push(line.to_string())
    });
    (lines, code)
}

#[test]
fn a_step_that_panics_fails_the_check_with_a_verdict() {
    let steps: Vec<Runnable> = vec![
        ("a", Box::new(|| Ok(String::new()))),
        (
            "b",
            Box::new(|| -> Outcome { panic!("index out of range") }),
        ),
        ("c", Box::new(|| -> Outcome { unreachable!("c ran") })),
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
    let steps: Vec<Runnable> = vec![(
        "footprint",
        Box::new(|| Err(Stop::Failed("it differs:\n- a: 1\n+ a: 2\n".into()))),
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

/// A child process that runs until it is stopped: git waiting for the end
/// of its input, which it is never sent. If the test fails before stopping
/// it, dropping the input it waits on ends it.
fn waiting_child() -> Command {
    let mut git = Command::new("git");
    git.args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    git
}

#[test]
fn a_panic_during_a_step_stops_the_running_children_and_names_the_step() {
    let current = Mutex::new("");
    let children = Children::new();
    let (id, _) = children.spawn(&mut waiting_child()).expect("git starts");
    let lines = RefCell::new(Vec::new());
    let steps: Vec<Runnable> = vec![
        ("a", Box::new(|| Ok(String::new()))),
        (
            "boot test",
            Box::new(|| {
                // As QEMU is mid-boot when the step panics.
                assert!(matches!(children.try_wait(id), Ok(None)), "the child runs");
                *lines.borrow_mut() = check_panic(&current, &children, &"QEMU hung");
                Ok(String::new())
            }),
        ),
    ];
    run_steps(steps, false, &current, &mut |_| {});
    assert_eq!(
        lines.into_inner(),
        [
            "check: boot test: FAILED: panicked: QEMU hung",
            "check FAILED at boot test"
        ]
    );
    // Nothing is left to stop: the hook stopped it.
    assert_eq!(children.stop_all().len(), 0);
}

#[test]
fn stopping_the_children_kills_them() {
    let children = Children::new();
    let (id, _) = children.spawn(&mut waiting_child()).expect("git starts");
    let stopped = children.stop_all();
    assert_eq!(stopped.len(), 1);
    let (stopped_id, status) = &stopped[0];
    assert_eq!(*stopped_id, id);
    // Killed, not ended by itself: git waiting for input would succeed
    // once that input closes.
    let status = status.as_ref().expect("waited for");
    assert!(!status.success(), "{status}");
    assert!(children.try_wait(id).is_err(), "no longer kept");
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
        let variable = |name: &str| {
            (name == "BISMUTH_REQUIRE_QEMU")
                .then_some(value)
                .flatten()
                .map(String::from)
        };
        assert_eq!(qemu_required(variable), required, "{value:?}");
    }
    // Another variable set does not count.
    assert!(!qemu_required(
        |name| (name != "BISMUTH_REQUIRE_QEMU").then(|| "1".into())
    ));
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

// The test executable is a file, so this path cannot name a program.
fn missing_qemu_path() -> PathBuf {
    std::env::current_exe()
        .unwrap()
        .join("missing QEMU with spaces")
}

/// Re-executed alone: check changes the panic hook and exits the process.
#[test]
#[ignore = "subprocess helper for check's environment forwarding"]
fn check_environment_helper() {
    assert_eq!(
        std::env::var("BISMUTH_CHECK_ENV_HELPER").as_deref(),
        Ok("run")
    );
    // Exercise discovery directly. The controlled boot step below only
    // checks how check() handles the separate requirement variable.
    let selected = (RULES.look_for_qemu)().expect("explicit QEMU override");
    assert_eq!(selected.as_os_str(), missing_qemu_path().as_os_str());
    crate::CHECK_STEPS_OVERRIDE.with(|steps| {
        *steps.borrow_mut() = Some(vec![
            ("environment probe", Box::new(|| Ok(String::new()))),
            (
                "boot test",
                Box::new(|| Err(Stop::QemuMissing("controlled missing QEMU".into()))),
            ),
        ]);
    });
    // With one test thread, libtest leaves its test-name prefix on this line.
    println!("\nBISMUTH_CHECK_ENV_HELPER_REACHED_126");
    crate::check().expect("check returns only on success");
    panic!("check unexpectedly returned");
}

/// Own the helper until it has exited, including on an assertion or timeout.
struct CheckHelper(std::process::Child);

impl Drop for CheckHelper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_check_helper(command: &mut Command) -> (std::process::ExitStatus, String, String) {
    use std::io::Read;
    use std::time::{Duration, Instant};

    let mut child = CheckHelper(command.spawn().expect("check helper starts"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("check helper can be waited for") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "check helper timed out: {command:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status, stdout, stderr)
}

#[test]
#[ignore = "subprocess helper for the real boot rule"]
fn boot_rule_helper() {
    let exe = std::env::current_exe().unwrap();
    // cargo() falls back to PATH if the variable is missing or not Unicode.
    let cargo = std::env::var("CARGO").expect("explicit Unicode build program");
    assert_eq!(PathBuf::from(cargo), exe.join("missing build program"));
    assert_eq!(
        std::env::var_os("BISMUTH_QEMU").as_deref(),
        Some(exe.as_os_str())
    );
    assert!(crate::BOOT_WORKLOAD.get().is_none());
    let Err(Stop::Failed(reason)) = run_rule(Rule::BootTest, &RULES) else {
        panic!("the real boot rule did not report a build failure");
    };
    assert!(
        reason.starts_with("could not start cargo build: "),
        "{reason}"
    );
    println!("\nBISMUTH_BOOT_RULE_BUILD_FAILED");
}

#[test]
fn boot_rule_propagates_the_first_build_failure() {
    let exe = std::env::current_exe().unwrap();
    // The executable is a file, so no program can be started below it.
    // QEMU lookup succeeds, but the first build fails before a guest starts.
    let (status, stdout, stderr) = run_check_helper(
        Command::new(&exe)
            .args([
                "--exact",
                "check_tests::boot_rule_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("BISMUTH_QEMU", &exe)
            .env("CARGO", exe.join("missing build program"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    assert!(status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| line == "BISMUTH_BOOT_RULE_BUILD_FAILED"),
        "{stdout}"
    );
}

#[test]
fn check_forwards_the_real_qemu_environment() {
    for (value, exit, verdict) in [
        (None, 3, "boot test NOT RUN: QEMU is not installed"),
        (Some(""), 3, "boot test NOT RUN: QEMU is not installed"),
        (Some("0"), 3, "boot test NOT RUN: QEMU is not installed"),
        (Some("1"), 1, "check FAILED at boot test"),
        (Some("false"), 1, "check FAILED at boot test"),
        (Some("00"), 1, "check FAILED at boot test"),
        (Some(" 0"), 1, "check FAILED at boot test"),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "check_tests::check_environment_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("BISMUTH_CHECK_ENV_HELPER", "run")
            .env("BISMUTH_QEMU", missing_qemu_path())
            .env_remove("BISMUTH_REQUIRE_QEMU")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(value) = value {
            command.env("BISMUTH_REQUIRE_QEMU", value);
        }
        let (status, stdout, stderr) = run_check_helper(&mut command);
        assert_eq!(status.code(), Some(exit), "{value:?}: {stdout}\n{stderr}");
        assert!(stderr.is_empty(), "{value:?}: {stderr}");
        let lines: Vec<_> = stdout.lines().collect();
        assert!(
            lines.contains(&"BISMUTH_CHECK_ENV_HELPER_REACHED_126"),
            "{stdout}"
        );
        let check_lines: Vec<_> = lines
            .iter()
            .copied()
            .filter(|line| line.starts_with("check") || line.starts_with("boot test"))
            .collect();
        let missing = if exit == 3 {
            "check: boot test: NOT RUN: controlled missing QEMU"
        } else {
            "check: boot test: FAILED: QEMU is not installed and BISMUTH_REQUIRE_QEMU is set: controlled missing QEMU"
        };
        assert_eq!(
            check_lines,
            ["check: environment probe: ok", missing, verdict],
            "{value:?}: {stdout}"
        );
        assert_eq!(lines.last().copied(), Some(verdict), "{value:?}: {stdout}");
        assert!(!lines.contains(&"check passed"), "{value:?}: {stdout}");
    }
}

// The observer only reads waited statuses; it never performs cleanup or panics.
type PanicCleanupObserver = Box<dyn Fn(&[(u32, std::io::Result<std::process::ExitStatus>)])>;
thread_local! {
    pub(super) static PANIC_CLEANUP_OBSERVER: RefCell<Option<PanicCleanupObserver>> =
        const { RefCell::new(None) };
}

#[test]
#[ignore = "subprocess helper for check's installed panic hook"]
fn check_panic_helper() {
    assert_eq!(
        std::env::var("BISMUTH_CHECK_PANIC_HELPER").as_deref(),
        Ok("run")
    );
    crate::CHECK_STEPS_OVERRIDE.with(|steps| {
        *steps.borrow_mut() = Some(vec![
            ("before panic", Box::new(|| Ok(String::new()))),
            (
                "waiting child panic",
                Box::new(|| {
                    let (id, _) = crate::CHILDREN
                        .spawn(&mut waiting_child())
                        .expect("git starts");
                    assert!(
                        matches!(crate::CHILDREN.try_wait(id), Ok(None)),
                        "the exact child is live"
                    );
                    PANIC_CLEANUP_OBSERVER.with(|observer| {
                        *observer.borrow_mut() = Some(Box::new(move |stopped| {
                            if stopped.iter().any(|(stopped_id, status)| {
                                *stopped_id == id
                                    && status.as_ref().is_ok_and(|status| !status.success())
                            }) {
                                // Ignore output errors: a hook observer must not panic.
                                use std::io::Write;
                                let _ = writeln!(
                                    std::io::stdout().lock(),
                                    "BISMUTH_CHECK_PANIC_KILLED_132"
                                );
                            }
                        }));
                    });
                    panic!("controlled waiting child panic");
                }),
            ),
        ]);
    });
    println!("\nBISMUTH_CHECK_PANIC_HELPER_REACHED_132");
    crate::check().expect("check returns only on success");
    panic!("check unexpectedly returned");
}

#[test]
fn check_installs_the_panic_hook_and_waits_for_its_live_child() {
    use std::io::Read;
    use std::time::{Duration, Instant};

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "check_tests::check_panic_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BISMUTH_CHECK_PANIC_HELPER", "run")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Killing the helper also closes git's input if a broken hook leaves it
    // waiting. That fallback is not the waited unsuccessful status proved above.
    let mut child = CheckHelper(command.spawn().expect("panic helper starts"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("panic helper can be waited for") {
            break status;
        }
        assert!(Instant::now() < deadline, "panic helper timed out");
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stdout}\n{stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(
        lines.contains(&"BISMUTH_CHECK_PANIC_HELPER_REACHED_132"),
        "{stdout}\n{stderr}"
    );
    assert!(
        lines.contains(&"BISMUTH_CHECK_PANIC_KILLED_132"),
        "no waited killed-child proof: {stdout}\n{stderr}"
    );
    let proof_and_report: Vec<_> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("check") || *line == "BISMUTH_CHECK_PANIC_KILLED_132")
        .collect();
    assert_eq!(
        proof_and_report,
        [
            "check: before panic: ok",
            "BISMUTH_CHECK_PANIC_KILLED_132",
            "check: waiting child panic: FAILED: panicked: controlled waiting child panic",
            "check FAILED at waiting child panic",
        ],
        "{stdout}\n{stderr}"
    );
    assert_eq!(
        lines.last().copied(),
        Some("check FAILED at waiting child panic"),
        "{stdout}\n{stderr}"
    );
}

type RunnableInterceptor = Box<dyn Fn(&'static str, &Action, Rules) -> Runnable<'static>>;
thread_local! {
    static RUNNABLE_INTERCEPTOR: RefCell<Option<RunnableInterceptor>> = const { RefCell::new(None) };
}

pub(super) fn intercept_runnable(
    name: &'static str,
    action: &Action,
    rules: Rules,
) -> Option<Runnable<'static>> {
    RUNNABLE_INTERCEPTOR.with(|interceptor| {
        interceptor
            .borrow()
            .as_ref()
            .map(|intercept| intercept(name, action, rules))
    })
}

/// Written apart from check_steps: holds the names, actions and their total order.
/// plan_problems also holds this list to workspace membership and argument shapes.
fn expected_dispatch_steps() -> Vec<Step> {
    let mut steps = vec![
        ("map", Action::Own(Rule::Map)),
        ("format", Action::Cargo(vec!["fmt", "--all", "--check"])),
    ];
    for (test, lint, package) in [
        ("unit tests (xtask)", "lints (xtask)", "xtask"),
        ("unit tests (acpi)", "lints (acpi)", "bismuth-acpi"),
        ("unit tests (apic)", "lints (apic)", "bismuth-apic"),
        (
            "unit tests (descriptors)",
            "lints (descriptors)",
            "bismuth-descriptors",
        ),
        ("unit tests (display)", "lints (display)", "bismuth-display"),
        ("unit tests (elf)", "lints (elf)", "bismuth-elf"),
        ("unit tests (fat32)", "lints (fat32)", "bismuth-fat32"),
        ("unit tests (frames)", "lints (frames)", "bismuth-frames"),
        ("unit tests (gpt)", "lints (gpt)", "bismuth-gpt"),
        ("unit tests (handoff)", "lints (handoff)", "bismuth-handoff"),
        ("unit tests (nvme)", "lints (nvme)", "bismuth-nvme"),
        ("unit tests (paging)", "lints (paging)", "bismuth-paging"),
        ("unit tests (pci)", "lints (pci)", "bismuth-pci"),
        ("unit tests (timers)", "lints (timers)", "bismuth-timers"),
    ] {
        steps.push((test, Action::Cargo(vec!["test", "--package", package])));
        steps.push((
            lint,
            Action::Cargo(vec![
                "clippy",
                "--package",
                package,
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ]),
        ));
    }
    for (plain, featured, package, target) in [
        (
            "lints (kernel)",
            "lints (kernel, qemu-exit)",
            "bismuth-kernel",
            "x86_64-unknown-none",
        ),
        (
            "lints (boot)",
            "lints (boot, qemu-exit)",
            "bismuth-boot",
            "x86_64-unknown-uefi",
        ),
    ] {
        steps.push((
            plain,
            Action::Cargo(vec![
                "clippy",
                "--package",
                package,
                "--target",
                target,
                "--",
                "-D",
                "warnings",
            ]),
        ));
        steps.push((
            featured,
            Action::Cargo(vec![
                "clippy",
                "--package",
                package,
                "--target",
                target,
                "--features",
                "qemu-exit",
                "--",
                "-D",
                "warnings",
            ]),
        ));
    }
    steps.extend([
        ("footprint", Action::Own(Rule::Footprint)),
        ("kernel file", Action::Own(Rule::KernelFile)),
        (
            "reproducible kernel file",
            Action::Own(Rule::ReproducibleKernelFile),
        ),
        ("boot test", Action::Own(Rule::BootTest)),
    ]);
    steps
}

#[test]
#[ignore = "subprocess helper for check's real plan conversion"]
fn check_dispatch_helper() {
    use std::rc::Rc;

    assert_eq!(
        std::env::var("BISMUTH_CHECK_DISPATCH_HELPER").as_deref(),
        Ok("run")
    );
    println!("\nBISMUTH_CHECK_DISPATCH_HELPER_REACHED_140");
    let expected = expected_dispatch_steps();
    assert_eq!(
        plan_problems(&expected, &workspace_packages()),
        Vec::<String>::new()
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let observed = Rc::clone(&events);
    RUNNABLE_INTERCEPTOR.with(|interceptor| {
        *interceptor.borrow_mut() = Some(Box::new(move |name, action, rules| {
            assert_rule_bindings(rules);
            let step = (name, action.clone());
            observed.borrow_mut().push(("construct", step.clone()));
            let observed = Rc::clone(&observed);
            (
                name,
                Box::new(move || {
                    observed.borrow_mut().push(("execute", step));
                    Ok(String::new())
                }),
            )
        }));
    });
    // Never execute this probe. If interception is missing, stop before check
    // can launch recursive cargo/build/QEMU work. No replacement plan is used.
    drop(runnable(
        "interception probe",
        Action::Own(Rule::Map),
        RULES,
    ));
    assert_eq!(
        *events.borrow(),
        [("construct", ("interception probe", Action::Own(Rule::Map)))]
    );
    events.borrow_mut().clear();
    crate::check().expect("the intercepted real plan passes");
    let wanted: Vec<_> = ["construct", "execute"]
        .into_iter()
        .flat_map(|phase| expected.iter().cloned().map(move |step| (phase, step)))
        .collect();
    let events = events.borrow();
    assert_eq!(
        events.len(),
        wanted.len(),
        "construction and execution count"
    );
    for (at, (actual, expected)) in events.iter().zip(&wanted).enumerate() {
        assert_eq!(actual, expected, "construction and execution event {at}");
    }
    println!("BISMUTH_CHECK_DISPATCH_PROVED_140");
}

#[test]
fn check_converts_and_executes_its_real_plan_with_real_rules() {
    use std::io::Read;
    use std::time::{Duration, Instant};

    let mut child = CheckHelper(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "check_tests::check_dispatch_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("BISMUTH_CHECK_DISPATCH_HELPER", "run")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("dispatch helper starts"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child
            .0
            .try_wait()
            .expect("dispatch helper can be waited for")
        {
            break status;
        }
        assert!(Instant::now() < deadline, "dispatch helper timed out");
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "{stdout}\n{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(
        lines.contains(&"BISMUTH_CHECK_DISPATCH_HELPER_REACHED_140"),
        "{stdout}"
    );
    assert!(
        lines.contains(&"BISMUTH_CHECK_DISPATCH_PROVED_140"),
        "{stdout}"
    );
    let reports: Vec<_> = lines
        .into_iter()
        .filter(|line| line.starts_with("check"))
        .collect();
    let mut expected: Vec<_> = expected_dispatch_steps()
        .iter()
        .map(|(name, _)| format!("check: {name}: ok"))
        .collect();
    expected.push("check passed".into());
    assert_eq!(reports, expected, "{stdout}");
}

// Only command preparation is replaced: boot still owns spawn and registration.
type BootRegisteredObserver = Box<dyn FnOnce(u32)>;
thread_local! {
    pub(super) static BOOT_COMMAND_OVERRIDE: RefCell<Option<Command>> = const { RefCell::new(None) };
    pub(super) static BOOT_REGISTERED_OBSERVER: RefCell<Option<BootRegisteredObserver>> =
        const { RefCell::new(None) };
}

const QUOTED_EXCEPTION: &str =
    "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=23 text=\"!!!! X64 Exception Type\"";

/// Give boot time to inspect the output while the native child is still live.
/// Natural expiry prints a final line even if the runner misses a real report.
#[test]
#[ignore = "serial output stand-in for the firmware exception test"]
fn firmware_serial_child() {
    use std::io::Write;
    use std::time::Duration;

    let report = std::env::var("BISMUTH_SERIAL_REPORT").unwrap();
    println!("\nBISMUTH BOOT OK\r\n{QUOTED_EXCEPTION}\r");
    if report == "yes" {
        print!("!!!! X64 Excep");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        print!("tion Type");
    }
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(if report == "yes" { 5 } else { 1 }));
    println!("BISMUTH KERNEL OK");
}

#[test]
fn boot_stops_only_on_a_firmware_exception_at_line_start() {
    let mut scenario = Scenario::new("serial", None, QUOTED_EXCEPTION.into(), 0);
    scenario.lines.push("BISMUTH KERNEL OK".into());
    for report in ["no", "yes"] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "check_tests::firmware_serial_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("BISMUTH_SERIAL_REPORT", report);
        BOOT_COMMAND_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(command));
        let result = crate::boot(
            "unused",
            None,
            "unused",
            None,
            false,
            false,
            None,
            None,
            &[],
            false,
        )
        .unwrap();
        assert!(crate::CHILDREN.list().is_empty());
        let reason = crate::boot_failure(&scenario, result.status, &result.serial);
        if report == "no" {
            assert_eq!(reason, None, "{}", result.serial);
            assert_eq!(result.status, Some(0));
        } else {
            assert_eq!(result.status, None);
            assert!(
                result.serial.ends_with("\n!!!! X64 Exception Type"),
                "{}",
                result.serial
            );
            assert_eq!(
                reason.as_deref(),
                Some(
                    "the firmware reported a processor exception and QEMU was stopped: !!!! X64 Exception Type"
                )
            );
        }
    }
}

#[test]
fn firmware_exception_diagnostic_uses_the_first_report_line() {
    let scenario = Scenario::new("serial", None, String::new(), 0);
    let reason = |serial: &str| crate::boot_failure(&scenario, None, serial).unwrap();
    for prefix in ["", "noise\n", "noise\r\n"] {
        assert_eq!(
            reason(&format!(
                "{prefix}!!!! X64 Exception Type - first\r\n!!!! X64 Exception Type - second"
            )),
            "the firmware reported a processor exception and QEMU was stopped: !!!! X64 Exception Type - first"
        );
    }
    for text in [
        QUOTED_EXCEPTION,
        " !!!! X64 Exception Type",
        "noise\r!!!! X64 Exception Type",
        "!!!! X64 Exception Typ",
    ] {
        assert!(reason(text).contains("did not exit"), "{text}");
    }
}

/// Native stand-in for QEMU. Stdin is null in boot, so readiness and the
/// fallback release use files. Its own deadline also bounds orphan lifetime
/// if the parent is killed or registration loses ownership of the child.
#[test]
#[ignore = "native waiting child for boot registration"]
fn boot_waiting_child() {
    use std::time::{Duration, Instant};
    let directory =
        PathBuf::from(std::env::var_os("BISMUTH_BOOT_CHILD_DIR").expect("child directory"));
    let deadline = Instant::now() + Duration::from_secs(10);
    std::fs::write(
        directory.join("ready"),
        format!("BISMUTH_BOOT_CHILD_READY_142 {}", std::process::id()),
    )
    .unwrap();
    while Instant::now() < deadline && !directory.join("release").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Natural expiry and fallback both succeed, unlike stop_all's kill.
}

#[test]
#[ignore = "subprocess helper for actual boot registration"]
fn boot_registration_helper() {
    use std::time::{Duration, Instant};
    let directory =
        PathBuf::from(std::env::var_os("BISMUTH_BOOT_PROBE_DIR").expect("probe directory"));
    println!("\nBISMUTH_BOOT_HELPER_REACHED_142");
    assert!(crate::CHILDREN.list().is_empty());
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "check_tests::boot_waiting_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BISMUTH_BOOT_CHILD_DIR", &directory)
        .stderr(Stdio::null());
    BOOT_COMMAND_OVERRIDE.with(|replacement| *replacement.borrow_mut() = Some(command));
    BOOT_REGISTERED_OBSERVER.with(|observer| {
        *observer.borrow_mut() = Some(Box::new(move |id| {
            let ready = format!("BISMUTH_BOOT_CHILD_READY_142 {id}");
            let deadline = Instant::now() + Duration::from_secs(5);
            while std::fs::read_to_string(directory.join("ready"))
                .ok()
                .as_deref()
                != Some(&ready)
            {
                assert!(
                    Instant::now() < deadline,
                    "exact native child did not become ready"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                crate::CHILDREN
                    .list()
                    .iter()
                    .map(|child| child.id())
                    .collect::<Vec<_>>(),
                [id]
            );
            assert!(
                matches!(crate::CHILDREN.try_wait(id), Ok(None)),
                "exact registered child is live"
            );
            let stopped = crate::CHILDREN.stop_all();
            assert_eq!(stopped.len(), 1, "cleanup waited for one child");
            let (stopped_id, status) = &stopped[0];
            assert_eq!(*stopped_id, id, "cleanup waited for the exact child");
            assert!(
                !status.as_ref().expect("waited exit status").success(),
                "cleanup killed the live child"
            );
            assert!(
                crate::CHILDREN.list().is_empty(),
                "cleanup emptied the registry"
            );
            println!("BISMUTH_BOOT_REGISTERED_KILLED_142 {id}");
        }));
    });
    // No monitor, firmware, discovery or QEMU-specific arguments are needed.
    let result = crate::boot(
        "unused",
        None,
        "unused",
        None,
        false,
        false,
        None,
        None,
        &[],
        false,
    );
    // stop_all removed the child before boot's ordinary wait, so this error
    // is expected. The observer's proof must precede any fallback cleanup.
    assert!(
        result.is_err(),
        "boot must notice the child was removed by cleanup"
    );
    assert!(
        BOOT_REGISTERED_OBSERVER.with(|observer| observer.borrow().is_none()),
        "registration observer ran"
    );
}

/// A failed probe releases the native child without claiming cleanup proof.
/// Failed runs leave this small directory for diagnosis; a hard-killed test
/// may leave it too. The child's own deadline does not depend on this guard.
struct BootProbeDirectory(PathBuf);
impl Drop for BootProbeDirectory {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), b"fallback");
    }
}

#[test]
fn boot_registers_its_live_child_for_cleanup() {
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    let directory = BootProbeDirectory(std::env::temp_dir().join(format!(
        "bismuth-boot-registration-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
    )));
    std::fs::create_dir(&directory.0).unwrap();
    let stdout_path = directory.0.join("stdout");
    let stderr_path = directory.0.join("stderr");
    // Regular files avoid unbounded pipe reads if a faulty helper inherits
    // output handles. Only this exact ignored test runs in the subprocess.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "check_tests::boot_registration_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BISMUTH_BOOT_PROBE_DIR", &directory.0)
        .stdout(std::fs::File::create(&stdout_path).unwrap())
        .stderr(std::fs::File::create(&stderr_path).unwrap());
    let mut child = CheckHelper(command.spawn().expect("boot registration helper starts"));
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("boot helper can be waited for") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "boot registration helper timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = std::fs::read_to_string(stdout_path).unwrap();
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(status.success(), "{stdout}\n{stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(
        lines.contains(&"BISMUTH_BOOT_HELPER_REACHED_142"),
        "{stdout}"
    );
    let ready = std::fs::read_to_string(directory.0.join("ready")).expect("native helper reached");
    let id: u32 = ready
        .strip_prefix("BISMUTH_BOOT_CHILD_READY_142 ")
        .expect("native helper marker")
        .parse()
        .unwrap();
    assert!(
        lines.contains(&format!("BISMUTH_BOOT_REGISTERED_KILLED_142 {id}").as_str()),
        "no waited killed-child proof: {stdout}"
    );
    assert!(
        !directory.0.join("release").exists(),
        "proof preceded fallback"
    );
    std::fs::remove_dir_all(&directory.0).unwrap();
}

const BOOT_PANIC_HELPER: &str = "check_tests::helper_for_boot_test_panic";
const BOOT_PANIC_DONE: &str = "boot-test-panic-hook-cleared-live-child";
const BOOT_PANIC: &str = "deliberate boot workload panic";

#[test]
fn boot_test_installs_the_child_cleanup_hook() {
    use std::io::Read;
    use std::time::{Duration, Instant};

    let mut helper = Command::new(std::env::current_exe().expect("this test program"))
        // Exercise libtest's single-thread reporting, which prefixes the output
        // with the helper name before the helper itself prints anything.
        .args([
            "--ignored",
            "--exact",
            BOOT_PANIC_HELPER,
            "--nocapture",
            "--test-threads=1",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .expect("helper starts");
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        match helper.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(error) => break Err(format!("waiting for helper: {error}")),
            Ok(None) if Instant::now() >= deadline => break Err("helper timed out".into()),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    // Also on timeout or a wait error. Killing the helper closes the waiting
    // git child's input, so even a broken cleanup hook cannot leave it running.
    let _ = helper.kill();
    let _ = helper.wait();
    let mut output = String::new();
    helper
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(
        ended.expect("helper finishes on time").success(),
        "{output}"
    );
    assert!(
        output.lines().any(|line| line == BOOT_PANIC_DONE),
        "{output}"
    );
}

#[test]
#[ignore = "run in isolation by boot_test_installs_the_child_cleanup_hook"]
fn helper_for_boot_test_panic() {
    if !std::env::args().any(|argument| argument == BOOT_PANIC_HELPER) {
        return;
    }
    // Covers an unexpected assertion too, without installing a hook here.
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            crate::BOOT_WORKLOAD.set(None);
            crate::CHILDREN.stop_all();
        }
    }
    let cleanup = Cleanup;
    crate::BOOT_WORKLOAD.set(Some(|update| {
        assert!(!update);
        let (id, _) = crate::CHILDREN
            .spawn(&mut waiting_child())
            .expect("git starts");
        assert!(
            matches!(crate::CHILDREN.try_wait(id), Ok(None)),
            "the child runs"
        );
        panic!("{BOOT_PANIC}");
    }));
    let result = std::panic::catch_unwind(|| crate::test(false));
    // Take the observation before fallback cleanup; otherwise fallback could
    // hide a missing hook. The unique panic proves the workload reached it.
    let cleared = crate::CHILDREN.list().is_empty();
    drop(cleanup);
    let payload = result.expect_err("the boot workload panics");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    assert_eq!(message, Some(BOOT_PANIC));
    assert!(
        cleared,
        "test() did not clean up its live child before fallback cleanup"
    );
    // Start a new line even when libtest has just printed the helper name.
    println!("\n{BOOT_PANIC_DONE}");
}
