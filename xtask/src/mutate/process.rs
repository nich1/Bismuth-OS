//! Building the tests in the copy and running them, to their end or, on the
//! fast path, to their first failure, with a time limit that kills a test
//! run and every process it started.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::Result;

/// The arguments of `cargo test` that take a value as the next argument.
const VALUE_FLAGS: [&str; 20] = [
    "-p",
    "--package",
    "-F",
    "--features",
    "--target",
    "--test",
    "--bench",
    "--bin",
    "--example",
    "-j",
    "--jobs",
    "--profile",
    "--manifest-path",
    "--exclude",
    "--color",
    "--config",
    "-Z",
    "--target-dir",
    "--message-format",
    "--lockfile-path",
];

/// The arguments for `cargo test` split into those for cargo, which build
/// the tests, and those for the test programs, which choose what runs: the
/// test name filter and everything after `--`.
pub fn split_test_arguments(arguments: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut cargo, mut tests) = (Vec::new(), Vec::new());
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            tests.extend(words.by_ref().cloned());
        } else if VALUE_FLAGS.contains(&word.as_str()) {
            cargo.push(word.clone());
            cargo.extend(words.next().cloned());
        } else if word.starts_with('-') {
            cargo.push(word.clone());
        } else {
            tests.push(word.clone());
        }
    }
    (cargo, tests)
}

/// Splits `text` into words at spaces, keeping text in double quotes as
/// one word.
pub fn words(text: &str) -> Vec<String> {
    let (mut out, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(word);
    }
    out
}

/// One test program built by `cargo test --no-run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestProgram {
    /// The program.
    pub path: PathBuf,
    /// Its package's folder, which cargo runs it in.
    pub folder: PathBuf,
}

/// The JSON string value of `"key":` in `text` at or after `from`, and
/// where it ends; `None` for a missing key or a value that is not a
/// string.
fn json_string(text: &str, key: &str, from: usize) -> Option<(String, usize)> {
    let pattern = format!("\"{key}\":\"");
    let start = text.get(from..)?.find(&pattern)? + from + pattern.len();
    let mut value = String::new();
    let mut chars = text[start..].char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((value, start + at + 1)),
            '\\' => match chars.next()?.1 {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'r' => value.push('\r'),
                'u' => {
                    let hex: String = (0..4)
                        .filter_map(|_| chars.next().map(|(_, c)| c))
                        .collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => value.push(other),
            },
            c => value.push(c),
        }
    }
    None
}

/// The test programs in the output of `cargo test --no-run
/// --message-format=json`: the artifacts built with the test profile that
/// have a program.
pub fn test_programs(json_lines: &str) -> Vec<TestProgram> {
    let mut programs = Vec::new();
    for line in json_lines.lines() {
        if !line.contains("\"reason\":\"compiler-artifact\"") {
            continue;
        }
        let Some(profile) = line.find("\"profile\":{") else {
            continue;
        };
        let profile_text = &line[profile..];
        let profile_text = &profile_text[..profile_text.find('}').unwrap_or(profile_text.len())];
        if !profile_text.contains("\"test\":true") {
            continue;
        }
        let Some((path, _)) = json_string(line, "executable", 0) else {
            continue;
        };
        let Some((manifest, _)) = json_string(line, "manifest_path", 0) else {
            continue;
        };
        let folder = Path::new(&manifest)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        programs.push(TestProgram {
            path: PathBuf::from(path),
            folder,
        });
    }
    programs
}

/// Why a build failed, from what cargo printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildFailure {
    /// The first line that starts with `error`, or the last line if none
    /// does.
    pub first_error: String,
    /// The first lines of the output from that line on.
    pub head: String,
}

/// How many lines of a build's error [`BuildFailure::head`] keeps.
const HEAD_LINES: usize = 15;

/// The [`BuildFailure`] in what cargo printed to its error output.
pub fn build_failure(output: &str) -> BuildFailure {
    let lines: Vec<&str> = output.lines().collect();
    match lines.iter().position(|line| line.starts_with("error")) {
        Some(first) => BuildFailure {
            first_error: lines[first].trim_end().to_string(),
            head: lines[first..lines.len().min(first + HEAD_LINES)].join("\n"),
        },
        None => BuildFailure {
            first_error: lines.last().map_or("", |line| line.trim_end()).to_string(),
            head: last_lines(output, HEAD_LINES),
        },
    }
}

/// Builds the tests with `cargo test --no-run <cargo_arguments>` in
/// `folder`, with build output in `target_dir`, writing what cargo printed
/// about the build to `log`. Returns the test programs, or `Err` with why
/// the build failed.
pub fn build(
    folder: &Path,
    target_dir: &Path,
    cargo_arguments: &[String],
    log: &Path,
) -> Result<std::result::Result<Vec<TestProgram>, BuildFailure>> {
    let output = cargo_command(folder, target_dir)
        .args([
            "test",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(cargo_arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not start cargo: {error}"))?;
    fs::write(log, &output.stderr)
        .map_err(|error| format!("could not write {}: {error}", log.display()))?;
    if output.status.success() {
        Ok(Ok(test_programs(&String::from_utf8_lossy(&output.stdout))))
    } else {
        Ok(Err(build_failure(&String::from_utf8_lossy(&output.stderr))))
    }
}

/// A `cargo` command run in `folder` with its build output in `target_dir`.
fn cargo_command(folder: &Path, target_dir: &Path) -> Command {
    let mut command = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    command
        .current_dir(folder)
        .env("CARGO_TARGET_DIR", target_dir);
    command
}

/// The last `count` lines of `text`.
pub fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// How a test run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Run {
    /// Every test program ran to its end and passed.
    Passed,
    /// A test program ran to its end and exited with a failure status; with
    /// the first failing test its output named.
    Failed(Option<String>),
    /// The fast path only: a test program was stopped at the first test it
    /// named as failed, and that test, run alone to its end, failed too.
    FailedAlone(String),
    /// The run took longer than it was allowed.
    TimedOut,
}

/// When a run of a test program may end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Each test program runs to its end; its exit status is the verdict.
    #[default]
    ToTheEnd,
    /// The fast path: a test program is killed as soon as its output names
    /// a failed test, which is then run alone to confirm it.
    StopAtFirstFailure,
}

/// The first test libtest reported as failed in `output`.
pub fn first_failure(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim_end()
            .strip_prefix("test ")?
            .strip_suffix(" ... FAILED")
            .map(str::to_string)
    })
}

/// The options of libtest that take a value as the next argument.
const LIBTEST_VALUE_OPTIONS: [&str; 7] = [
    "--skip",
    "--test-threads",
    "--logfile",
    "--format",
    "--color",
    "-Z",
    "--shuffle-seed",
];

/// The arguments that run only the test `test` of a program run with
/// `arguments`: its options (`--ignored`, `--skip <name>` and so on) kept,
/// its test name filters left out, then `--exact` and the name.
pub fn alone_arguments(arguments: &[String], test: &str) -> Vec<String> {
    let mut alone = Vec::new();
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if LIBTEST_VALUE_OPTIONS.contains(&word.as_str()) {
            alone.push(word.clone());
            alone.extend(words.next().cloned());
        } else if word.starts_with('-') {
            alone.push(word.clone());
        }
    }
    if !alone.iter().any(|word| word == "--exact") {
        alone.push("--exact".into());
    }
    alone.push(test.to_string());
    alone
}

/// What a run tells, each time a test program starts and ends: its process
/// id and program once it runs, `None` once it is gone.
pub type Started<'a> = &'a mut dyn FnMut(Option<(u32, &Path)>);

/// How one run of one test program ended.
enum Ended {
    /// It exited; whether with success.
    Exited(bool),
    /// It was killed when its output named this test as failed.
    StoppedAt(String),
    /// It was killed at the deadline.
    TimedOut,
}

/// Runs `program` with `arguments` in its package's folder, writing its
/// output to `log`, until it exits or `deadline`; with `stop_early`, also
/// until its output names a failed test. Tells `started` the process id
/// once it runs and `None` once it is gone.
fn run_one(
    program: &TestProgram,
    arguments: &[String],
    deadline: Instant,
    log: &Path,
    stop_early: bool,
    started: Started<'_>,
) -> Result<Ended> {
    let file =
        File::create(log).map_err(|error| format!("could not write {}: {error}", log.display()))?;
    let copy = file
        .try_clone()
        .map_err(|error| format!("could not write {}: {error}", log.display()))?;
    let mut child = Command::new(&program.path)
        .args(arguments)
        .current_dir(&program.folder)
        .env("CARGO_MANIFEST_DIR", &program.folder)
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(copy)
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", program.path.display()))?;
    started(Some((child.id(), &program.path)));
    // How much of the log has been read for a failure.
    let mut seen = 0;
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Ended::Exited(status.success())),
            Ok(None) if Instant::now() >= deadline => {
                kill_tree(&mut child);
                break Ok(Ended::TimedOut);
            }
            Ok(None) => {
                if stop_early {
                    let length = fs::metadata(log).map_or(0, |data| data.len());
                    if length != seen {
                        seen = length;
                        let output = fs::read_to_string(log).unwrap_or_default();
                        if let Some(test) = first_failure(&output) {
                            kill_tree(&mut child);
                            break Ok(Ended::StoppedAt(test));
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                kill_tree(&mut child);
                break Err(format!(
                    "could not wait for {}: {error}",
                    program.path.display()
                ));
            }
        }
    };
    started(None);
    ended
}

/// Runs each test program in turn with `arguments`, in its package's
/// folder, writing its output to `log`, and stops at the first that fails.
///
/// With [`Mode::ToTheEnd`] a program fails only when it ran to its end and
/// exited with a failure status; the failed test's name is read from its
/// output only to name it. With [`Mode::StopAtFirstFailure`] a program is
/// killed as soon as its output names a failed test; that test is then run
/// alone (`--exact`) to its end, and only a failure status counts. If it
/// passes alone, the whole program runs again to its end and its status
/// counts.
///
/// Each program run may take `limit` (the confirming runs get it again);
/// past it, the program is killed with every process it started. `started`
/// is told the process id of each program run once it runs, and `None`
/// once it is gone.
pub fn run(
    programs: &[TestProgram],
    arguments: &[String],
    limit: Duration,
    log: &Path,
    mode: Mode,
    started: Started<'_>,
) -> Result<Run> {
    let deadline = Instant::now() + limit;
    let stop_early = mode == Mode::StopAtFirstFailure;
    let failed =
        |log: &Path| Run::Failed(first_failure(&fs::read_to_string(log).unwrap_or_default()));
    for program in programs {
        let test = match run_one(program, arguments, deadline, log, stop_early, started)? {
            Ended::Exited(true) => continue,
            Ended::Exited(false) => return Ok(failed(log)),
            Ended::TimedOut => return Ok(Run::TimedOut),
            Ended::StoppedAt(test) => test,
        };
        // Confirm the early stop: the test alone, to its end.
        let alone = alone_arguments(arguments, &test);
        let deadline = Instant::now() + limit;
        match run_one(program, &alone, deadline, log, false, started)? {
            Ended::Exited(false) => return Ok(Run::FailedAlone(test)),
            Ended::TimedOut => return Ok(Run::TimedOut),
            Ended::Exited(true) | Ended::StoppedAt(_) => {}
        }
        // It passed alone: the whole program, to its end, decides.
        let deadline = Instant::now() + limit;
        match run_one(program, arguments, deadline, log, false, started)? {
            Ended::Exited(true) | Ended::StoppedAt(_) => {}
            Ended::Exited(false) => return Ok(failed(log)),
            Ended::TimedOut => return Ok(Run::TimedOut),
        }
    }
    Ok(Run::Passed)
}

/// Kills `child` and every process it started, then waits for it.
fn kill_tree(child: &mut Child) {
    stop_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Kills the process `pid` and every process it started: on Windows with
/// `taskkill /F /T`; elsewhere every descendant, found through `pgrep -P`
/// one generation at a time, then all killed at once.
pub fn stop_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let mut pids = vec![pid.to_string()];
        let mut next = 0;
        while next < pids.len() {
            if let Ok(output) = Command::new("pgrep").args(["-P", &pids[next]]).output() {
                pids.extend(
                    String::from_utf8_lossy(&output.stdout)
                        .split_whitespace()
                        .map(String::from),
                );
            }
            next += 1;
        }
        let _ = Command::new("kill")
            .arg("-KILL")
            .args(&pids)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// The name of the program the running process `pid` runs, or `None` when
/// no process has that id; `Err` when it cannot tell. On Windows it asks
/// `tasklist`; on Linux it reads `/proc/<pid>/stat` (a process that ended
/// but was not waited for does not count) and `/proc/<pid>/comm` (a name
/// cut to 15 bytes); elsewhere it asks `kill -0`, which gives no name (an
/// empty one).
pub fn running(pid: u32) -> Result<Option<String>> {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|error| format!("could not start tasklist: {error}"))?;
        if !output.status.success() {
            return Err(format!("tasklist failed ({})", output.status));
        }
        // `"name.exe","1234","Console","1","10,000 K"`, or a line saying no
        // task matches.
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| {
                let fields: Vec<&str> = line.trim().split("\",\"").collect();
                (fields.len() > 1 && fields[1] == pid.to_string())
                    .then(|| fields[0].trim_start_matches('"').to_string())
            }))
    }
    #[cfg(unix)]
    {
        if Path::new("/proc/self").exists() {
            // A process that has ended but not been waited for (state `Z`)
            // no longer runs.
            let ended = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| Some(stat[stat.rfind(')')? + 1..].trim_start().starts_with('Z')))
                .unwrap_or(true);
            if ended {
                return Ok(None);
            }
            return Ok(fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|name| name.trim_end().to_string()));
        }
        let status = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| format!("could not start kill: {error}"))?;
        Ok(status.success().then(String::new))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        Err("cannot tell which processes run on this platform".into())
    }
}

/// Whether `running`, a name [`running`] gave, can be the program named
/// `recorded` (a file name, with or without `.exe`): the same name without
/// `.exe`, ignoring case, or the 15-byte start Linux keeps of it. An empty
/// name, which says nothing, can be any program.
pub fn same_program(recorded: &str, running: &str) -> bool {
    let plain = |name: &str| {
        let lower = name.to_ascii_lowercase();
        lower
            .strip_suffix(".exe")
            .map_or(lower.clone(), str::to_string)
    };
    let (recorded, running) = (plain(recorded), plain(running));
    running.is_empty()
        || recorded == running
        || (running.len() >= 15 && recorded.starts_with(&running))
}
