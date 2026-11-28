//! Building the tests in the copy and running them, with a time limit that
//! kills a test run and every process it started.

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

/// Builds the tests with `cargo test --no-run <cargo_arguments>` in
/// `folder`, with build output in `target_dir`, writing what cargo printed
/// about the build to `log`. Returns the test programs, or `Err` with the
/// log's last lines if the build failed.
pub fn build(
    folder: &Path,
    target_dir: &Path,
    cargo_arguments: &[String],
    log: &Path,
) -> Result<std::result::Result<Vec<TestProgram>, String>> {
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
        Ok(Err(last_lines(
            &String::from_utf8_lossy(&output.stderr),
            15,
        )))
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
    /// Every test program passed.
    Passed,
    /// A test program failed; with the first failing test it named.
    Failed(Option<String>),
    /// The run took longer than it was allowed.
    TimedOut,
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

/// Runs each test program in turn with `arguments`, in its package's
/// folder, writing its output to `log`, and stops at the first test that
/// fails: as soon as the program reports it, the program is killed. The
/// whole run may take `limit`; past it, the program running is killed with
/// every process it started.
pub fn run(
    programs: &[TestProgram],
    arguments: &[String],
    limit: Duration,
    log: &Path,
) -> Result<Run> {
    let deadline = Instant::now() + limit;
    for program in programs {
        let file = File::create(log)
            .map_err(|error| format!("could not write {}: {error}", log.display()))?;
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
        // How much of the log has been read for a failure.
        let mut seen = 0;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    kill_tree(&mut child);
                    return Ok(Run::TimedOut);
                }
                Ok(None) => {
                    // libtest names each test as it finishes, so the first
                    // failure ends the run without waiting for the slowest
                    // test.
                    let length = fs::metadata(log).map_or(0, |data| data.len());
                    if length != seen {
                        seen = length;
                        let output = fs::read_to_string(log).unwrap_or_default();
                        if let Some(test) = first_failure(&output) {
                            kill_tree(&mut child);
                            return Ok(Run::Failed(Some(test)));
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    kill_tree(&mut child);
                    return Err(format!(
                        "could not wait for {}: {error}",
                        program.path.display()
                    ));
                }
            }
        };
        if !status.success() {
            let output = fs::read_to_string(log).unwrap_or_default();
            return Ok(Run::Failed(first_failure(&output)));
        }
    }
    Ok(Run::Passed)
}

/// Kills `child` and every process it started, then waits for it.
fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        // `/T` takes the processes it started with it.
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        // Every descendant, found through `pgrep -P` one generation at a
        // time, then all killed at once.
        let mut pids = vec![child.id().to_string()];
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
    let _ = child.kill();
    let _ = child.wait();
}
