//! `cargo xtask mutate`: breaks the code of one package or file in small
//! ways, one at a time, runs the tests that should notice, and reports each
//! break no test noticed.
//!
//! It never writes in the working tree. It works in a copy of the
//! repository, `target/mutate/repo`, holding exactly the files git would
//! see (tracked, and untracked but not ignored), refreshed at the start of
//! each run and kept between runs, with its own build folder,
//! `target/mutate/repo/target`; [`mirror`] refuses a copy whose real place
//! is not there, and any link on the way to it or inside it. Each change is
//! written in the copy, built with `cargo test --no-run`, its test programs
//! run to their end, and the file put back in the copy. A run that is
//! stopped at any point leaves a changed file in the copy at most, and the
//! next run's refresh puts it back; it may also leave a test program
//! running, which the next run stops ([`lock`]).
//!
//! What it changes, and where it does not, is in [`kinds`] and [`scan`].

mod kinds;
mod lock;
mod mirror;
mod process;
mod scan;
#[cfg(test)]
mod tests;

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use kinds::Kind;
use lock::Lock;
use mirror::Mirror;
use process::{Mode, Run};

use crate::Result;

/// Where the copy of the repository lives, under the repository.
const COPY: [&str; 3] = ["target", "mutate", "repo"];

/// The shortest time limit on one test run when none is given, and how many
/// times the unchanged run's time the limit is otherwise.
const LEAST_LIMIT: Duration = Duration::from_secs(10);
const LIMIT_TIMES: u32 = 5;

/// The exit code for a mistake in the arguments, or another run holding
/// the lock.
const USAGE_EXIT: u8 = 2;

/// What the arguments asked for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    package: Option<String>,
    file: Option<String>,
    test: Option<Vec<String>>,
    list: bool,
    limit: Option<usize>,
    seed: Option<u64>,
    timeout: Option<Duration>,
    only: Vec<Kind>,
    /// The `--lines` ranges, first to last line, sorted, with overlapping
    /// and adjacent ones merged; empty for the whole file.
    lines: Vec<(usize, usize)>,
    mode: Mode,
}

/// Reads one `--lines` value, `<a>-<b>` or several separated by commas,
/// into `ranges`.
fn line_ranges(value: &str, ranges: &mut Vec<(usize, usize)>) -> std::result::Result<(), String> {
    for range in value.split(',') {
        let malformed =
            || format!("--lines takes <a>-<b>, or several separated by commas, not {range:?}");
        let (from, to) = range.split_once('-').ok_or_else(malformed)?;
        let line = |text: &str| text.parse::<usize>().map_err(|_| malformed());
        let (from, to) = (line(from)?, line(to)?);
        if from == 0 || from > to {
            return Err(format!(
                "--lines {range}: give a first line from 1 up to the last"
            ));
        }
        ranges.push((from, to));
    }
    Ok(())
}

/// `ranges` sorted, with those that overlap or meet merged into one.
fn merged(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::new();
    for (from, to) in ranges {
        match joined.last_mut() {
            Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
            _ => joined.push((from, to)),
        }
    }
    joined
}

/// Ranges as `--lines` takes them: `300-345,500-560`.
fn ranges_text(ranges: &[(usize, usize)]) -> String {
    let parts: Vec<String> = ranges
        .iter()
        .map(|(from, to)| format!("{from}-{to}"))
        .collect();
    parts.join(",")
}

/// Reads the arguments after `mutate`.
fn parse(args: &[&str]) -> std::result::Result<Options, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        if *flag == "--list" {
            options.list = true;
            continue;
        }
        if *flag == "--stop-at-first-failure" {
            options.mode = Mode::StopAtFirstFailure;
            continue;
        }
        let value = rest
            .next()
            .ok_or_else(|| format!("{flag} needs a value"))?
            .to_string();
        let number = |value: &str| {
            value
                .parse::<u64>()
                .map_err(|_| format!("{flag} takes a whole number, not {value:?}"))
        };
        let seen = match *flag {
            "--package" => options.package.replace(value).is_some(),
            "--file" => options.file.replace(value).is_some(),
            "--test" => options.test.replace(process::words(&value)).is_some(),
            "--limit" => {
                let limit = usize::try_from(number(&value)?).unwrap_or(usize::MAX);
                if limit == 0 {
                    return Err("--limit must be at least 1".into());
                }
                options.limit.replace(limit).is_some()
            }
            "--seed" => options.seed.replace(number(&value)?).is_some(),
            "--timeout" => {
                let seconds = number(&value)?;
                if seconds == 0 {
                    return Err("--timeout must be at least 1".into());
                }
                options
                    .timeout
                    .replace(Duration::from_secs(seconds))
                    .is_some()
            }
            "--only" => {
                let was = !options.only.is_empty();
                for name in value.split(',') {
                    let kind = Kind::named(name).ok_or_else(|| {
                        let names: Vec<&str> =
                            kinds::KINDS.iter().map(|kind| kind.name()).collect();
                        format!(
                            "--only: no kind {name:?}; the kinds are {}",
                            names.join(", ")
                        )
                    })?;
                    options.only.push(kind);
                }
                was
            }
            // May be given more than once.
            "--lines" => {
                line_ranges(&value, &mut options.lines)?;
                false
            }
            other => return Err(format!("unknown argument {other:?}")),
        };
        if seen {
            return Err(format!("{flag} is given twice"));
        }
    }
    if options.package.is_none() && options.file.is_none() {
        return Err("give --package <name> or --file <path>".into());
    }
    if !options.lines.is_empty() && options.file.is_none() {
        return Err("--lines needs --file".into());
    }
    options.lines = merged(std::mem::take(&mut options.lines));
    if options.seed.is_some() && options.limit.is_none() {
        return Err("--seed picks a sample, so it needs --limit".into());
    }
    Ok(options)
}

/// One change planned in one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mutation {
    /// The file, relative to the repository, with `/` between names.
    pub file: String,
    /// The line the change starts on, from 1.
    pub line: usize,
    /// The change.
    pub change: kinds::Change,
    /// The changed line or lines before, on one line.
    pub before: String,
    /// The same after the change.
    pub after: String,
}

/// `text` with every run of whitespace made one space, trimmed.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The changes to make to `text`, the file `file`, as [`Mutation`]s.
pub fn mutations_in(file: &str, text: &str) -> Result<Vec<Mutation>> {
    let changes = kinds::changes(text).map_err(|error| format!("{file}: {error}"))?;
    Ok(changes
        .into_iter()
        .map(|change| {
            let from = text[..change.start].rfind('\n').map_or(0, |at| at + 1);
            let to = text[change.end..]
                .find('\n')
                .map_or(text.len(), |at| change.end + at);
            let mut before = one_line(&text[from..to]);
            let after = one_line(&format!(
                "{}{}{}",
                &text[from..change.start],
                change.replacement,
                &text[change.end..to]
            ));
            // A change over several lines, such as a guard clause removed:
            // its first and last line.
            let lines: Vec<&str> = text[from..to].lines().collect();
            if let [first, .., last] = lines[..]
                && lines.len() > 2
            {
                before = format!("{} ... {}", one_line(first), one_line(last));
            }
            Mutation {
                file: file.to_string(),
                line: scan::line_of(text, change.start),
                change,
                before,
                after,
            }
        })
        .collect())
}

/// A test-only file: `tests.rs`, or anything in a `tests` folder.
fn is_test_file(file: &str) -> bool {
    let parts: Vec<&str> = file.split('/').collect();
    parts.last() == Some(&"tests.rs") || parts[..parts.len() - 1].contains(&"tests")
}

/// A module declaration `mod <name>;` found in a file.
#[derive(Debug, PartialEq, Eq)]
struct ModuleDeclaration {
    name: String,
    /// The `#[path = "..."]` it carries, if any.
    path: Option<String>,
    /// Whether it is under `#[cfg(test)]`.
    test_only: bool,
}

/// The `mod <name>;` declarations in `text`, outside inline modules.
fn module_declarations(text: &str) -> Result<Vec<ModuleDeclaration>> {
    let source = scan::Source::new(text)?;
    let mut found = Vec::new();
    for i in 0..source.tokens.len() {
        let declared = source.is(i, "mod")
            && source.is(i + 2, ";")
            && source.parent[i].is_none()
            && source
                .tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == scan::Tok::Ident);
        if !declared {
            continue;
        }
        // The attributes right before it: `#`, `[`, ..., `]` groups, with
        // `pub` and `pub(...)` between.
        let mut path = None;
        let mut at = i;
        while at > 0 {
            let before = at - 1;
            // The token before the bracket that `before` closes.
            let opener = source.partner[before].checked_sub(1);
            if source.is(before, "pub") {
                at = before;
            } else if source.is(before, ")") && opener.is_some_and(|o| source.is(o, "pub")) {
                at = opener.unwrap_or(0);
            } else if source.is(before, "]") && opener.is_some_and(|o| source.is(o, "#")) {
                let open = source.partner[before];
                if source.is(open + 1, "path") && source.is(open + 2, "=") {
                    path = path_value(source.text_of(open + 3));
                }
                at = opener.unwrap_or(0);
            } else {
                break;
            }
        }
        found.push(ModuleDeclaration {
            name: source.text_of(i + 1).to_string(),
            path,
            test_only: !source.code[i],
        });
    }
    Ok(found)
}

/// The path a `#[path = ...]` string literal names, with `/` between
/// names: a plain string with its `\\` read as `\`, or a raw string
/// (`r"..."`, `r#"..."#`) as written, and then each `\` taken as `/`.
fn path_value(literal: &str) -> Option<String> {
    let text = match literal.strip_prefix('r') {
        Some(raw) => {
            let hashes = &raw[..raw.len() - raw.trim_start_matches('#').len()];
            raw.strip_prefix(hashes)?
                .strip_suffix(hashes)?
                .strip_prefix('"')?
                .strip_suffix('"')?
                .to_string()
        }
        None => literal
            .strip_prefix('"')?
            .strip_suffix('"')?
            .replace("\\\\", "\\"),
    };
    Some(text.replace('\\', "/"))
}

/// The file a module declaration in `file` names, relative to the
/// repository: its `#[path]` taken from `file`'s folder, or `<name>.rs` or
/// `<name>/mod.rs` in the folder `file`'s modules live in.
fn declared_file(root: &Path, file: &str, declaration: &ModuleDeclaration) -> Option<String> {
    let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
    if let Some(path) = &declaration.path {
        return Some(normalize(&format!("{folder}/{path}")));
    }
    let stem = file.rsplit('/').next().unwrap_or(file);
    let modules = if matches!(stem, "lib.rs" | "main.rs" | "mod.rs") {
        folder.to_string()
    } else {
        format!("{folder}/{}", stem.trim_end_matches(".rs"))
    };
    [
        format!("{modules}/{}.rs", declaration.name),
        format!("{modules}/{}/mod.rs", declaration.name),
    ]
    .into_iter()
    .find(|candidate| root.join(candidate).is_file())
}

/// `path` with `.` and `folder/..` taken out.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// A file a package compiles in as a module of its own with a `#[path]`
/// declaration, as `xtask` does with code of the boot stage and the kernel.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CompiledIn {
    /// The file, relative to the repository.
    file: String,
    /// The module's name, which its tests' names start with.
    module: String,
    /// The file the declaration is in.
    declared_in: String,
}

/// The files of a package a mutation may change, and the files it compiles
/// in with a `#[path]`.
type PackageFiles = (Vec<String>, Vec<CompiledIn>);

/// A package of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    folder: String,
    name: String,
    /// Whether it builds on the development machine: it is one of the
    /// workspace's `default-members`, or there is no such list. `boot` and
    /// `kernel` build only for their own targets.
    host: bool,
}

/// The packages of the workspace whose manifest is in `root`.
fn workspace_packages(root: &Path) -> Result<Vec<Package>> {
    let read = |path: &str| {
        fs::read_to_string(root.join(path))
            .map_err(|error| format!("could not read {path}: {error}"))
    };
    let manifest = read("Cargo.toml")?;
    let list = |key: &str| {
        manifest
            .lines()
            .find(|line| line.starts_with(&format!("{key} = [")))
            .map(|line| line.split('"').skip(1).step_by(2).collect::<Vec<_>>())
    };
    let members = list("members").ok_or("Cargo.toml has no one-line `members` list")?;
    let host = list("default-members");
    members
        .into_iter()
        .map(|folder| {
            let own = read(&format!("{folder}/Cargo.toml"))?;
            let name = own
                .lines()
                .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
                .ok_or_else(|| format!("{folder}/Cargo.toml has no name"))?;
            Ok(Package {
                folder: folder.to_string(),
                name: name.to_string(),
                host: host.as_ref().is_none_or(|host| host.contains(&folder)),
            })
        })
        .collect()
}

/// The source files of `package` that a mutation may change: those its
/// crate roots reach through `mod` declarations not under `#[cfg(test)]`,
/// without test-only files. Also returns the files it compiles in with a
/// `#[path]`, under `#[cfg(test)]` or not, in any of its files, test code
/// included: how `xtask` tests code of the boot stage and the kernel.
fn package_files(root: &Path, package: &Package) -> Result<PackageFiles> {
    let mut pending: Vec<String> = ["src/lib.rs", "src/main.rs"]
        .iter()
        .map(|file| format!("{}/{file}", package.folder))
        .filter(|file| root.join(file).is_file())
        .collect();
    if let Ok(entries) = fs::read_dir(root.join(&package.folder).join("src/bin")) {
        let mut bins: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".rs"))
            .map(|name| format!("{}/src/bin/{name}", package.folder))
            .collect();
        bins.sort();
        pending.extend(bins);
    }
    // Each file to read, and whether it is one of the package's own (reached
    // outside `#[cfg(test)]`) or reached only through test code, read for
    // its `#[path]` declarations alone.
    let mut pending: Vec<(String, bool)> = pending.into_iter().map(|file| (file, true)).collect();
    let (mut files, mut under_test, mut path_modules) = (Vec::new(), Vec::new(), Vec::new());
    while let Some((file, own)) = pending.pop() {
        if files.contains(&file) || (!own && under_test.contains(&file)) {
            continue;
        }
        let text = fs::read_to_string(root.join(&file))
            .map_err(|error| format!("could not read {file}: {error}"))?;
        for declaration in module_declarations(&text).map_err(|error| format!("{file}: {error}"))? {
            let Some(found) = declared_file(root, &file, &declaration) else {
                continue;
            };
            if declaration.path.is_some() {
                path_modules.push(CompiledIn {
                    file: found.clone(),
                    module: declaration.name.clone(),
                    declared_in: file.clone(),
                });
            }
            let theirs = own && !declaration.test_only && !is_test_file(&found);
            pending.push((found, theirs));
        }
        if own {
            files.push(file);
        } else {
            under_test.push(file);
        }
    }
    files.sort();
    path_modules.sort();
    path_modules.dedup();
    Ok((files, path_modules))
}

/// What to mutate and which tests to run.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    files: Vec<String>,
    tests: Vec<String>,
    /// Why these tests, for the first line of the output.
    why: String,
}

/// The repository path of `file` as given: relative to the current folder
/// or absolute, with either kind of slash.
fn repository_path(root: &Path, file: &str) -> std::result::Result<String, String> {
    let given = env::current_dir()
        .map_err(|error| format!("could not read the current folder: {error}"))?
        .join(file);
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|error| format!("--file {file}: {error}"))
    };
    let (given, root) = (canonical(&given)?, canonical(root)?);
    let relative = given
        .strip_prefix(&root)
        .map_err(|_| format!("--file {file} is not in the repository"))?;
    Ok(relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/"))
}

/// Works out the files and the tests from the options; `Err` is a usage
/// error.
fn target(
    root: &Path,
    options: &Options,
    visible: &[String],
) -> std::result::Result<Target, String> {
    let packages = workspace_packages(root)?;
    let file = match &options.file {
        Some(file) => {
            let file = repository_path(root, file)?;
            if !visible.contains(&file) {
                return Err(format!("{file} is not a file git sees in the repository"));
            }
            if !file.ends_with(".rs") {
                return Err(format!("{file} is not a Rust file"));
            }
            if is_test_file(&file) && options.test.is_none() {
                return Err(format!(
                    "{file} is test-only: there is no code to mutate in it"
                ));
            }
            Some(file)
        }
        None => None,
    };
    let package = match &options.package {
        Some(name) => Some(
            packages
                .iter()
                .find(|package| package.name == *name)
                .ok_or_else(|| {
                    let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
                    format!("no package {name:?}; the packages are {}", names.join(", "))
                })?
                .clone(),
        ),
        None => None,
    };
    let filtered = |package: &Package| vec!["--package".to_string(), package.name.clone()];
    let (files, tests, why) = match (package, file) {
        (Some(package), None) => {
            let (files, _) = package_files(root, &package)?;
            let tests = filtered(&package);
            (files, tests, format!("the tests of {}", package.name))
        }
        (package, Some(file)) => {
            if let Some((from, to)) = options.lines.last() {
                let text = fs::read_to_string(root.join(&file))
                    .map_err(|error| format!("could not read {file}: {error}"))?;
                let count = text.lines().count();
                if *to > count {
                    return Err(format!(
                        "--lines {from}-{to} goes past the end of {file}, which has {count} lines"
                    ));
                }
            }
            // A file of the boot stage or the kernel that `xtask` compiles
            // in under a module name of its own, or several, from the
            // `#[path]` declarations its sources hold.
            let xtask = packages.iter().find(|package| package.name == "xtask");
            let compiled: Vec<CompiledIn> = match xtask {
                Some(xtask) => package_files(root, xtask)?
                    .1
                    .into_iter()
                    .filter(|compiled| compiled.file == file)
                    .collect(),
                None => Vec::new(),
            };
            let mut modules: Vec<&str> = compiled.iter().map(|c| c.module.as_str()).collect();
            modules.dedup();
            let mut declared_in: Vec<&str> =
                compiled.iter().map(|c| c.declared_in.as_str()).collect();
            declared_in.sort_unstable();
            declared_in.dedup();
            let named = |names: &[&str]| match names {
                [one] => one.to_string(),
                [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
                [] => String::new(),
            };
            let as_modules = format!(
                "as its module{} {}",
                if modules.len() == 1 { "" } else { "s" },
                named(&modules)
            );
            let in_xtask = |xtask: &Package| {
                // One filter goes where `cargo test` takes it; several go
                // after `--`, where the test program runs any test whose
                // name holds one of them.
                let mut tests = filtered(xtask);
                if modules.len() > 1 {
                    tests.push("--".into());
                }
                tests.extend(modules.iter().map(|module| module.to_string()));
                let why = if modules.len() == 1 {
                    format!(
                        "xtask compiles {file} in {as_modules} (a #[path] module in {}), so its \
                         tests are that module's",
                        named(&declared_in)
                    )
                } else {
                    format!(
                        "xtask compiles {file} in {as_modules} (#[path] modules in {}), so its \
                         tests are those modules'",
                        named(&declared_in)
                    )
                };
                (tests, why)
            };
            let owner = packages
                .iter()
                .filter(|package| file.starts_with(&format!("{}/", package.folder)))
                .max_by_key(|package| package.folder.len())
                .cloned();
            // A file of a package must be reached from its crate root
            // outside `#[cfg(test)]`, unless explicit tests select it. One of a package
            // that builds only for its own target, and that no host package
            // compiles in, no host test builds, unless `--test` says which.
            let own = |package: &Package| -> std::result::Result<(Vec<String>, String), String> {
                if options.test.is_none() && !package_files(root, package)?.0.contains(&file) {
                    return Err(format!(
                        "{file} is not reached from the crate root of {} outside #[cfg(test)]: \
                         it is test code, or not built",
                        package.name
                    ));
                }
                if !package.host && options.test.is_none() {
                    if !modules.is_empty() {
                        return Err(format!(
                            "{file} is built only for {0}'s own target, so no test of {0} \
                             builds it on the host; xtask compiles it in {as_modules}: leave \
                             out --package, or give --package xtask",
                            package.name
                        ));
                    }
                    return Err(format!(
                        "{file} is built only for {}'s own target, and xtask compiles it in \
                         nowhere that mutate can see (no `#[path]` module it reads names it; it \
                         does not read one inside an inline `mod {{ }}`, under `cfg_attr` or made \
                         by a macro): if none does, no host test builds this file and only the \
                         boot test (`cargo xtask test`) exercises it. Give --test to choose \
                         tests anyway",
                        package.name
                    ));
                }
                Ok((
                    filtered(package),
                    format!(
                        "{file} is in {}, so its tests are the package's own",
                        package.name
                    ),
                ))
            };
            let in_xtask_too = !modules.is_empty();
            let (tests, why) = match (&package, in_xtask_too, &owner) {
                (Some(package), true, _) if package.name == "xtask" => in_xtask(package),
                (Some(package), _, Some(owner)) if *package == *owner => own(package)?,
                (Some(package), _, _) => {
                    return Err(format!("{file} is not in the package {}", package.name));
                }
                (None, true, _) => in_xtask(xtask.expect("found above")),
                (None, false, Some(owner)) => own(owner)?,
                (None, false, None) => return Err(format!("{file} is in no package")),
            };
            (vec![file], tests, why)
        }
        (None, None) => unreachable!("parse needs one of them"),
    };
    Ok(match &options.test {
        Some(tests) => Target {
            files,
            tests: tests.clone(),
            why: "given with --test".into(),
        },
        None => Target { files, tests, why },
    })
}

/// The indices of a sample of `limit` of `count` mutations, picked with
/// `seed`, in order: the same arguments give the same sample.
pub fn sample(count: usize, limit: usize, seed: u64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    // SplitMix64, then a Fisher-Yates shuffle.
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    for i in (1..count).rev() {
        let j = usize::try_from(next() % (i as u64 + 1)).unwrap_or(0);
        order.swap(i, j);
    }
    order.truncate(limit);
    order.sort_unstable();
    order
}

/// What became of one mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A test program ran to its end and failed; the first test its output
    /// named as failed, if any.
    Noticed(Option<String>),
    /// The fast path: a test program was stopped at this test's failure,
    /// and the test failed again run alone to its end.
    NoticedAlone(String),
    /// Every test program ran to its end and passed.
    NotNoticed,
    /// The changed code did not build; the first error line.
    DidNotBuild(String),
    /// The tests took longer than the limit.
    TimedOut,
}

impl Verdict {
    fn words(&self) -> String {
        match self {
            Verdict::Noticed(Some(test)) => format!("noticed by {test}"),
            Verdict::Noticed(None) => "noticed".into(),
            Verdict::NoticedAlone(test) => {
                format!("noticed by {test} (fast path: stopped there, then failed alone)")
            }
            Verdict::NotNoticed => "NOT NOTICED".into(),
            Verdict::DidNotBuild(error) => format!("did not build: {error}"),
            Verdict::TimedOut => "timed out".into(),
        }
    }
}

/// A mutation as one line: where, what kind, before and after.
pub fn describe(mutation: &Mutation) -> String {
    let after = if mutation.after.is_empty() {
        "(nothing)".to_string()
    } else {
        format!("`{}`", mutation.after)
    };
    format!(
        "{}:{} {}: `{}` -> {after}",
        mutation.file,
        mutation.line,
        mutation.change.kind.name(),
        mutation.before
    )
}

/// The end of the report: the four counts, and the mutations no test
/// noticed as a list to paste into a pull request.
pub fn summary(results: &[(Mutation, Verdict)]) -> Vec<String> {
    let count = |wanted: fn(&Verdict) -> bool| results.iter().filter(|(_, v)| wanted(v)).count();
    let noticed = count(|v| matches!(v, Verdict::Noticed(_) | Verdict::NoticedAlone(_)));
    let missed = count(|v| *v == Verdict::NotNoticed);
    let unbuilt = count(|v| matches!(v, Verdict::DidNotBuild(_)));
    let timed_out = count(|v| *v == Verdict::TimedOut);
    let mut lines = vec![format!(
        "mutate: {} mutations: {noticed} noticed, {missed} NOT NOTICED, {timed_out} timed out, \
         {unbuilt} did not build (not tested)",
        results.len()
    )];
    if unbuilt > 0 {
        lines.push(format!(
            "mutate: {unbuilt} of the {} mutations did not build, so no test ran on them; their \
             lines above give the first error",
            results.len()
        ));
    }
    if missed == 0 {
        lines.push(if unbuilt == 0 {
            "mutate: every mutation was noticed or timed out".into()
        } else {
            "mutate: every mutation that was tested was noticed or timed out".into()
        });
    } else {
        lines.push(String::new());
        lines.push("Not noticed by any test:".into());
        lines.push(String::new());
        for (mutation, _) in results.iter().filter(|(_, v)| *v == Verdict::NotNoticed) {
            let after = if mutation.after.is_empty() {
                "removed".to_string()
            } else {
                format!("`{}`", mutation.after)
            };
            lines.push(format!(
                "- `{}:{}` {}: `{}` -> {after}",
                mutation.file,
                mutation.line,
                mutation.change.kind.name(),
                mutation.before
            ));
        }
    }
    lines
}

/// A time as a person reads it: `850 ms`, `4.2 s`, `3 min 5 s`.
pub fn duration_text(time: Duration) -> String {
    let millis = time.as_millis();
    if millis < 1000 {
        format!("{millis} ms")
    } else if millis < 60_000 {
        format!("{}.{} s", millis / 1000, millis % 1000 / 100)
    } else {
        let seconds = time.as_secs();
        if seconds < 3600 {
            format!("{} min {} s", seconds / 60, seconds % 60)
        } else {
            format!("{} h {} min", seconds / 3600, seconds % 3600 / 60)
        }
    }
}

/// A run of mutations in a copy.
pub struct Job<'a> {
    /// The copy, which `files` of the source are refreshed into.
    pub mirror: Mirror,
    /// Every file of the source the copy holds.
    pub files: Vec<String>,
    /// Whether the copy is made a git repository, for tests that list the
    /// repository's files with git.
    pub git: bool,
    /// The mutations, in the order to run them.
    pub mutations: &'a [Mutation],
    /// The arguments for `cargo test`.
    pub tests: Vec<String>,
    /// The time limit on one test run, or `None` for a multiple of the
    /// unchanged run's time.
    pub timeout: Option<Duration>,
    /// Whether test programs run to their end or stop at a failure.
    pub mode: Mode,
    /// The lock the run holds, told which test program is running.
    pub lock: Option<&'a Lock>,
}

/// Why a job stopped before its end.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The tests failed, or did not build, with the code unchanged, before
    /// any change.
    Baseline(String),
    /// The copy stopped building with the code unchanged during the run.
    Broken(String),
    /// Another run holds the lock.
    Held(String),
    /// Anything else that went wrong.
    Error(String),
}

impl From<String> for Stopped {
    fn from(error: String) -> Stopped {
        Stopped::Error(error)
    }
}

/// After this many changes in a row that do not build, the copy is built
/// unchanged to see that the copy itself still builds.
const UNBUILT_IN_A_ROW: usize = 2;

/// Runs a job, reporting as it goes through `say`, and returns what became
/// of each mutation.
pub fn execute(
    job: &Job,
    say: &mut dyn FnMut(&str),
) -> std::result::Result<Vec<(Mutation, Verdict)>, Stopped> {
    let started = Instant::now();
    let copy = job.mirror.root().to_path_buf();
    let first_run = !copy.join("target").exists();
    let refreshed = job.mirror.refresh(&job.files)?;
    say(&format!(
        "mutate: the copy in {} holds {} files ({} written, {} removed)",
        copy.display(),
        job.files.len(),
        refreshed.written,
        refreshed.removed
    ));
    if job.git {
        let git = job.mirror.own_folder(".git", false)?;
        if !git.exists() {
            git_init(&copy)?;
        }
    }
    let target_dir = job.mirror.own_folder("target", true)?;
    let (cargo_arguments, test_arguments) = process::split_test_arguments(&job.tests);
    let build_log = target_dir.join("mutate-build.log");
    let test_log = target_dir.join("mutate-test.log");
    for log in [&build_log, &test_log] {
        mirror::not_a_link(log)?;
    }
    let mut started_program = |running: Option<(u32, &Path)>| {
        if let Some(lock) = job.lock {
            lock.test_program(running);
        }
    };
    say(&format!(
        "mutate: building and running `cargo test {}` with the code unchanged{}",
        job.tests.join(" "),
        if first_run {
            " (the first build in the copy builds everything)"
        } else {
            ""
        }
    ));
    let build_started = Instant::now();
    let programs = match process::build(&copy, &target_dir, &cargo_arguments, &build_log)? {
        Ok(programs) => programs,
        Err(failure) => {
            return Err(Stopped::Baseline(format!(
                "the tests do not build with the code unchanged ({}):\n{}",
                build_log.display(),
                failure.head
            )));
        }
    };
    let build_time = build_started.elapsed();
    if programs.is_empty() {
        return Err(Stopped::Baseline(
            "`cargo test` built no test programs for these arguments".into(),
        ));
    }
    let run_started = Instant::now();
    let generous = Duration::from_secs(30 * 60);
    match process::run(
        &programs,
        &test_arguments,
        generous,
        &test_log,
        Mode::ToTheEnd,
        &mut started_program,
    )? {
        Run::Passed => {}
        Run::Failed(test) => {
            return Err(Stopped::Baseline(format!(
                "the tests fail with the code unchanged{} ({})",
                test.map(|test| format!(", first {test}"))
                    .unwrap_or_default(),
                test_log.display()
            )));
        }
        Run::FailedAlone(_) => unreachable!("the unchanged run goes to its end"),
        Run::TimedOut => {
            return Err(Stopped::Baseline(
                "the unchanged tests ran for 30 minutes".into(),
            ));
        }
    }
    let run_time = run_started.elapsed();
    let limit = job
        .timeout
        .unwrap_or_else(|| (run_time * LIMIT_TIMES).max(LEAST_LIMIT));
    say(&format!(
        "mutate: unchanged: built in {}, tests passed in {} ({} test program{}); the limit on \
         one test run is {}",
        duration_text(build_time),
        duration_text(run_time),
        programs.len(),
        if programs.len() == 1 { "" } else { "s" },
        duration_text(limit)
    ));
    let Some(first) = job.mutations.first() else {
        say("mutate: there is nothing to mutate");
        return Ok(Vec::new());
    };
    // Builds the copy as it is, unchanged, to see that it still builds.
    let still_builds = |done: usize| -> std::result::Result<(), Stopped> {
        match process::build(&copy, &target_dir, &cargo_arguments, &build_log)? {
            Ok(_) => Ok(()),
            Err(failure) => Err(Stopped::Broken(format!(
                "the copy no longer builds with the code unchanged, after {done} of {} \
                 mutations, so the changes that did not build say nothing ({}):\n{}",
                job.mutations.len(),
                build_log.display(),
                failure.head
            ))),
        }
    };
    // Rebuild once with the first file rewritten unchanged: the time of one
    // mutation's build.
    job.mirror.touch(&first.file)?;
    let rebuild_started = Instant::now();
    still_builds(0)?;
    let one = rebuild_started.elapsed() + run_time;
    say(&format!(
        "mutate: {} mutations; one takes about {} (a build of {} and the tests), so about {} in \
         all",
        job.mutations.len(),
        duration_text(one),
        duration_text(rebuild_started.elapsed()),
        duration_text(one * u32::try_from(job.mutations.len()).unwrap_or(u32::MAX))
    ));
    let mut results = Vec::new();
    let total = job.mutations.len();
    let loop_started = Instant::now();
    let mut unbuilt_in_a_row = 0;
    for (index, mutation) in job.mutations.iter().enumerate() {
        let started_one = Instant::now();
        let original = fs::read(job.mirror.path(&mutation.file))
            .map_err(|error| format!("could not read {} in the copy: {error}", mutation.file))?;
        let text = String::from_utf8_lossy(&original).into_owned();
        let (Some(head), Some(tail)) = (
            text.get(..mutation.change.start),
            text.get(mutation.change.end..),
        ) else {
            return Err(Stopped::Error(format!(
                "{} changed while the run was starting",
                mutation.file
            )));
        };
        let changed = format!("{head}{}{tail}", mutation.change.replacement);
        job.mirror.write(&mutation.file, changed.as_bytes())?;
        let verdict = (|| -> Result<Verdict> {
            let programs = match process::build(&copy, &target_dir, &cargo_arguments, &build_log)? {
                Ok(programs) => programs,
                Err(failure) => return Ok(Verdict::DidNotBuild(failure.first_error)),
            };
            Ok(
                match process::run(
                    &programs,
                    &test_arguments,
                    limit,
                    &test_log,
                    job.mode,
                    &mut started_program,
                )? {
                    Run::Passed => Verdict::NotNoticed,
                    Run::Failed(test) => Verdict::Noticed(test),
                    Run::FailedAlone(test) => Verdict::NoticedAlone(test),
                    Run::TimedOut => Verdict::TimedOut,
                },
            )
        })();
        // Put the file back before anything else, even after an error.
        job.mirror.write(&mutation.file, &original)?;
        let verdict = verdict?;
        let done = index + 1;
        let left = loop_started.elapsed() / u32::try_from(done).unwrap_or(1)
            * u32::try_from(total - done).unwrap_or(0);
        say(&format!(
            "mutate: [{done}/{total}] {}: {} ({}{})",
            describe(mutation),
            verdict.words(),
            duration_text(started_one.elapsed()),
            if done < total {
                format!(", about {} left", duration_text(left))
            } else {
                String::new()
            }
        ));
        let unbuilt = matches!(verdict, Verdict::DidNotBuild(_));
        results.push((mutation.clone(), verdict));
        unbuilt_in_a_row = if unbuilt { unbuilt_in_a_row + 1 } else { 0 };
        if unbuilt_in_a_row == UNBUILT_IN_A_ROW {
            still_builds(done)?;
            unbuilt_in_a_row = 0;
        }
    }
    if results
        .iter()
        .any(|(_, verdict)| matches!(verdict, Verdict::DidNotBuild(_)))
    {
        still_builds(total)?;
    }
    say(&format!(
        "mutate: done in {}",
        duration_text(started.elapsed())
    ));
    Ok(results)
}

/// Makes the copy a git repository of its own, so that tests listing the
/// repository's files with git see the copy's files.
fn git_init(copy: &Path) -> Result<()> {
    let mut command = Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(name);
    }
    let status = command
        .current_dir(copy)
        .args(["init", "-q", "."])
        .status()
        .map_err(|error| format!("could not start git: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("git init failed in {} ({status})", copy.display()))
    }
}

/// Prints one line and flushes it, so that progress shows as it happens.
fn say(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

/// `cargo xtask mutate <args>`.
pub fn main(args: &[&str]) -> ExitCode {
    let usage = |message: &str| {
        eprintln!("mutate: {message}\n\n{}", crate::USAGE);
        ExitCode::from(USAGE_EXIT)
    };
    let options = match parse(args) {
        Ok(options) => options,
        Err(message) => return usage(&message),
    };
    let root = crate::root();
    let visible = match crate::map_rows::repository_files(&root) {
        Ok(files) => files,
        Err(error) => {
            eprintln!("mutate: {error}");
            return ExitCode::FAILURE;
        }
    };
    let target = match target(&root, &options, &visible) {
        Ok(target) => target,
        Err(message) => return usage(&message),
    };
    let place = Place {
        target: root.join(COPY[0]),
        copy: COPY
            .iter()
            .fold(root.to_path_buf(), |path, part| path.join(part)),
        git: true,
    };
    match plan_and_run(&root, &options, &target, visible, &place, &mut |line| {
        say(line)
    }) {
        Ok(_) => ExitCode::SUCCESS,
        Err(Stopped::Baseline(message)) => {
            eprintln!("mutate: stopped before mutating: {message}");
            ExitCode::FAILURE
        }
        Err(Stopped::Broken(message)) => {
            eprintln!("mutate: stopped: {message}");
            ExitCode::FAILURE
        }
        Err(Stopped::Held(message)) => {
            eprintln!("mutate: not started: {message}");
            ExitCode::from(USAGE_EXIT)
        }
        Err(Stopped::Error(message)) => {
            eprintln!("mutate: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The mutations of `target`'s files the options choose, in order, and how
/// many of the kinds chosen lie outside the `--lines` ranges.
fn chosen(root: &Path, options: &Options, target: &Target) -> Result<(Vec<Mutation>, usize)> {
    let mut all = Vec::new();
    for file in &target.files {
        let text = fs::read_to_string(root.join(file))
            .map_err(|error| format!("could not read {file}: {error}"))?;
        all.extend(mutations_in(file, &text)?);
    }
    all.retain(|mutation| options.only.is_empty() || options.only.contains(&mutation.change.kind));
    let of_the_kinds = all.len();
    all.retain(|mutation| {
        options.lines.is_empty()
            || options
                .lines
                .iter()
                .any(|(from, to)| (*from..=*to).contains(&mutation.line))
    });
    let outside = of_the_kinds - all.len();
    Ok((
        match options.limit {
            Some(limit) => {
                let picked = sample(all.len(), limit, options.seed.unwrap_or(1));
                picked.into_iter().map(|index| all[index].clone()).collect()
            }
            None => all,
        },
        outside,
    ))
}

/// Where a run keeps its copy.
struct Place {
    /// The `target` folder the copy lies in.
    target: PathBuf,
    /// The copy; its lock is the file `lock` next to it.
    copy: PathBuf,
    /// Whether the copy is made a git repository.
    git: bool,
}

/// Plans the mutations of `target` in the source `root`, of which
/// `visible` are the files the copy holds, and runs them in `place`,
/// holding its lock, reporting through `say`. Returns what became of each.
fn plan_and_run(
    root: &Path,
    options: &Options,
    target: &Target,
    visible: Vec<String>,
    place: &Place,
    say: &mut dyn FnMut(&str),
) -> std::result::Result<Vec<(Mutation, Verdict)>, Stopped> {
    let (mutations, outside) = chosen(root, options, target)?;
    say(&format!(
        "mutate: tests: `cargo test {}`: {}",
        target.tests.join(" "),
        target.why
    ));
    say(&format!(
        "mutate: {} mutations in {} ({} file{}){}",
        mutations.len(),
        if target.files.len() == 1 {
            target.files[0].clone()
        } else {
            target.files.join(", ")
        },
        target.files.len(),
        if target.files.len() == 1 { "" } else { "s" },
        match options.limit {
            Some(limit) => format!(
                ", a sample of at most {limit} with seed {}",
                options.seed.unwrap_or(1)
            ),
            None => String::new(),
        }
    ));
    if !options.lines.is_empty() {
        // What is counted: with `--only`, the kinds it names.
        let of = if options.only.is_empty() {
            "of the file"
        } else {
            "of the file of the kinds --only names"
        };
        say(&format!(
            "mutate: --lines {}: {}",
            ranges_text(&options.lines),
            match outside {
                0 => format!("no other mutation {of} lies outside these lines"),
                1 => format!(
                    "1 more mutation {of} lies outside these lines and is left out, so the run \
                     is partial"
                ),
                _ => format!(
                    "{outside} more mutations {of} lie outside these lines and are left out, so \
                     the run is partial"
                ),
            }
        ));
    }
    if options.list {
        for (index, mutation) in mutations.iter().enumerate() {
            say(&format!("[{}] {}", index + 1, describe(mutation)));
        }
        return Ok(Vec::new());
    }
    let files: Vec<String> = visible
        .into_iter()
        .filter(|file| !file.ends_with('/'))
        .collect();
    let mirror = Mirror::new(root, &place.target, &place.copy)?;
    let lock_path = place
        .copy
        .parent()
        .ok_or_else(|| Stopped::Error("the copy has no folder above it".into()))?
        .join("lock");
    let lock = Lock::take(&lock_path, say).map_err(|refused| match refused {
        lock::Refused::Held(message) => Stopped::Held(message),
        lock::Refused::Error(message) => Stopped::Error(message),
    })?;
    if options.mode == Mode::StopAtFirstFailure {
        say(
            "mutate: --stop-at-first-failure: a test program is killed at the first test it \
             names as failed, which is then run alone to confirm; faster, but it stops tests \
             mid-way, so do not use it with tests that leave files or other state behind",
        );
    }
    let job = Job {
        mirror,
        files,
        git: place.git,
        mutations: &mutations,
        tests: target.tests.clone(),
        timeout: options.timeout,
        mode: options.mode,
        lock: Some(&lock),
    };
    let results = execute(&job, say)?;
    for line in summary(&results) {
        say(&line);
    }
    Ok(results)
}
