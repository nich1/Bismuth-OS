//! The lock that keeps two runs of `cargo xtask mutate` from sharing one
//! copy: a file next to the copy, `target/mutate/lock`, created only if it
//! does not exist, naming the run's process and its start, and the test
//! program it is running at the moment. It is removed when the run ends.
//!
//! A run that was killed leaves it behind. The next run finds that the
//! process it names no longer runs (as [`process::running`] tells), says
//! so and takes it over; if the test program the lock names still runs, it
//! stops it and every process it started first, since nothing else will:
//! without `unsafe`, the tool cannot tie its children's lives to its own.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::process;

/// A held lock, removed when dropped.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
    /// Its first two lines: who holds it and since when.
    holder: String,
}

/// Why the lock was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Another run holds it.
    Held(String),
    /// Something went wrong while looking.
    Error(String),
}

/// A process the lock names: its id and its program's file name.
#[derive(Debug, PartialEq, Eq)]
pub struct Named {
    pub pid: u32,
    pub program: String,
}

/// What a lock file says.
#[derive(Debug, PartialEq, Eq)]
pub struct Holder {
    /// The run.
    pub run: Named,
    /// When it started, in seconds since 1970.
    pub started: u64,
    /// The test program it was running, if any.
    pub test: Option<Named>,
}

/// The file name of `path`, for a lock line.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// Seconds since 1970.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// Reads a lock file's text: `run <pid> <program>`, `started <seconds>`,
/// and optionally `test <pid> <program>`.
pub fn read(text: &str) -> Option<Holder> {
    let mut lines = text.lines();
    let named = |line: Option<&str>, key: &str| -> Option<Named> {
        let rest = line?.strip_prefix(key)?.strip_prefix(' ')?;
        let (pid, program) = rest.split_once(' ')?;
        Some(Named {
            pid: pid.parse().ok()?,
            program: program.to_string(),
        })
    };
    let run = named(lines.next(), "run")?;
    let started = lines.next()?.strip_prefix("started ")?.parse().ok()?;
    let test = named(lines.next(), "test");
    Some(Holder { run, started, test })
}

/// Whether the process `named` names still runs, as far as can be told:
/// `Err` when it cannot be told.
fn still_runs(named: &Named) -> Result<bool, String> {
    Ok(process::running(named.pid)?
        .is_some_and(|name| process::same_program(&named.program, &name)))
}

impl Lock {
    /// Takes the lock at `path` for this process, telling `say` when it
    /// takes over one a killed run left, and stopping the test program
    /// that run left running.
    pub fn take(path: &Path, say: &mut dyn FnMut(&str)) -> Result<Lock, Refused> {
        let program = std::env::current_exe()
            .map(|exe| file_name(&exe))
            .unwrap_or_default();
        let holder = format!("run {} {program}\nstarted {}\n", std::process::id(), now());
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut file) => {
                    file.write_all(holder.as_bytes()).map_err(|error| {
                        Refused::Error(format!("could not write {}: {error}", path.display()))
                    })?;
                    return Ok(Lock {
                        path: path.to_path_buf(),
                        holder,
                    });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Refused::Error(format!(
                        "could not create {}: {error}",
                        path.display()
                    )));
                }
            }
            let text = match fs::read_to_string(path) {
                Ok(text) => text,
                // Removed in between: try again.
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(Refused::Error(format!(
                        "could not read {}: {error}",
                        path.display()
                    )));
                }
            };
            let Some(left) = read(&text) else {
                return Err(Refused::Held(format!(
                    "{} exists but names no run; if no other run is going on, remove it",
                    path.display()
                )));
            };
            if still_runs(&left.run).map_err(Refused::Error)? {
                return Err(Refused::Held(format!(
                    "another run, process {} ({}), started {} s ago, holds {}; two runs would \
                     share one copy, so wait for it to end",
                    left.run.pid,
                    left.run.program,
                    now().saturating_sub(left.started),
                    path.display()
                )));
            }
            say(&format!(
                "mutate: taking over {}, left by process {}, which is no longer running",
                path.display(),
                left.run.pid
            ));
            if let Some(test) = &left.test
                && still_runs(test).map_err(Refused::Error)?
            {
                say(&format!(
                    "mutate: the test program that run started, process {} ({}), is still \
                     running: stopping it and every process it started",
                    test.pid, test.program
                ));
                process::stop_tree(test.pid);
            }
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Refused::Error(format!(
                        "could not remove {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        Err(Refused::Held(format!(
            "another run took {} first",
            path.display()
        )))
    }

    /// Records in the lock the test program now running, `None` once it
    /// is gone, so that a run after this one is killed can stop it.
    pub fn test_program(&self, running: Option<(u32, &Path)>) {
        let mut text = self.holder.clone();
        if let Some((pid, program)) = running {
            text.push_str(&format!("test {pid} {}\n", file_name(program)));
        }
        // Only a later run reads it; failing to write loses nothing now.
        let _ = fs::write(&self.path, text);
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
