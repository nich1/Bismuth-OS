//! The feature map's rule for additions: which files `docs/map.md` must
//! name, so that a file added without a row fails `cargo xtask check`.
//!
//! The files looked at are those the next commit would see: the ones git
//! tracks that still exist, and the untracked ones it does not ignore (see
//! [`repository_files`]). Of those, the map must name, in a code span:
//!
//! - every `.rs` file under a top-level folder's `src/`, the source of each
//!   package;
//! - every file under `tools/`, `.github/` and `.githooks/`;
//! - every folder directly under `.claude/` that holds files, whose files
//!   are many and alike (one row for the role definitions, one for the
//!   procedures).
//!
//! Everything else is left to the reader: files at the top level, other
//! files under a package's `src/`, test data under a package's `tests/`, the
//! documents in `docs/`, nested repositories, and anything inside a file,
//! such as a new function, command or feature of a package.

use std::path::Path;
use std::process::Command;

use crate::Result;

/// The files of the repository whose top folder is `root`, as paths
/// relative to it with `/` between names, sorted: those git tracks that
/// still exist on disk, and the untracked ones it does not ignore, as
/// `git ls-files --cached --others --exclude-standard` lists them. A nested
/// repository or worktree comes out as one entry ending in `/`.
///
/// Fails if git cannot be started, or `root` is not the top of a repository.
pub fn repository_files(root: &Path) -> Result<Vec<String>> {
    let top = git_output(root, &["rev-parse", "--show-cdup"])?;
    if !top.trim().is_empty() {
        return Err(format!(
            "{} is not the top of a git repository",
            root.display()
        ));
    }
    let listing = git_output(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let mut files: Vec<String> = listing
        .split('\0')
        .filter(|path| !path.is_empty())
        // A file deleted but not yet removed from git's index: the map's
        // existence check refuses a row for it, so none is asked for.
        .filter(|path| root.join(path).exists())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// The variables that point git at a repository other than the one in the
/// folder it runs in. A hook or a tool that wraps git sets them; left in
/// place they would make git list, or change, that other repository.
const GIT_ELSEWHERE: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// Runs git in `dir`, on the repository in `dir`, and returns what it
/// printed, or why it failed.
fn git_output(dir: &Path, args: &[&str]) -> Result<String> {
    output_of(git_command("git", dir, args), args)
}

/// The command that runs `program`, git, with `args` in `dir`, on the
/// repository in `dir`: without the [`GIT_ELSEWHERE`] variables.
fn git_command(program: &str, dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    for name in GIT_ELSEWHERE {
        command.env_remove(name);
    }
    command.current_dir(dir).args(args);
    command
}

/// What the git `command`, given `args`, printed, or why it failed.
fn output_of(mut command: Command, args: &[&str]) -> Result<String> {
    let dir = command
        .get_current_dir()
        .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf);
    let output = command
        .output()
        .map_err(|error| format!("could not start git to list the files: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| format!("git {} printed a non-UTF-8 path", args[0]))
}

/// The path the map must name for the file `path`, if it must name one: the
/// file itself, or for a file under `.claude/`, its folder there. A folder
/// entry, which is how git lists a nested repository, needs none.
fn needed_row(path: &str) -> Option<&str> {
    if path.ends_with('/') {
        return None;
    }
    let mut parts = path.splitn(3, '/');
    let (top, second, rest) = (parts.next()?, parts.next(), parts.next());
    match (top, second, rest) {
        (".claude", Some(folder), Some(_)) => Some(&path[..".claude/".len() + folder.len()]),
        ("tools" | ".github" | ".githooks", Some(_), _) => Some(path),
        (_, Some("src"), Some(_)) if path.ends_with(".rs") => Some(path),
        _ => None,
    }
}

/// The paths the map, which names `named`, must name for `files` but does
/// not, each once, in order.
pub fn unnamed(files: &[String], named: &[&str]) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for path in files.iter().filter_map(|file| needed_row(file)) {
        if !named.contains(&path) && !missing.iter().any(|known| known == path) {
            missing.push(path.to_string());
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::{git_command, output_of, repository_files, unnamed};
    use std::ffi::OsStr;
    use std::path::Path;

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn a_source_file_or_tool_without_a_row_is_reported() {
        let files = strings(&[
            ".claude/agents/a.md",
            ".claude/agents/b.md",
            ".claude/settings.json",
            ".claude/skills/x/SKILL.md",
            ".github/workflows/ci.yml",
            ".githooks/commit-msg",
            "Cargo.toml",
            "README.md",
            "boot/Cargo.toml",
            "boot/src/main.rs",
            "boot/src/uefi/file.rs",
            "docs/boot.md",
            "elf/src/place/tests.rs",
            "elf/tests/data/x.bin",
            "kernel/src/linker.ld",
            "tools/check.sh",
        ]);
        let named = [
            ".claude/agents",
            "boot/src/main.rs",
            "tools/check.sh",
            ".github/workflows/ci.yml",
        ];
        assert_eq!(
            unnamed(&files, &named),
            [
                ".claude/skills",
                ".githooks/commit-msg",
                "boot/src/uefi/file.rs",
                "elf/src/place/tests.rs"
            ]
        );
        // A folder named does not stand for the files in it, outside
        // `.claude/`.
        let files = strings(&["boot/src/main.rs", "tools/a.sh"]);
        assert_eq!(
            unnamed(&files, &["boot/src", "tools"]),
            ["boot/src/main.rs", "tools/a.sh"]
        );
    }

    #[test]
    fn a_nested_repository_is_not_reported() {
        // How git lists a nested repository or worktree: one folder entry.
        let files = strings(&["wt/", ".claude/worktrees/", "tools/sub/", "a/src/"]);
        assert_eq!(unnamed(&files, &[]), Vec::<String>::new());
    }

    #[test]
    fn git_runs_on_the_repository_in_its_folder_whatever_the_variables_say() {
        let dir = Path::new("some/folder");
        let command = git_command("git", dir, &["ls-files", "-z"]);
        assert_eq!(command.get_program(), "git");
        assert_eq!(command.get_current_dir(), Some(dir));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [OsStr::new("ls-files"), OsStr::new("-z")]
        );
        // Removed, whatever this process has: none is passed on to git.
        let mut envs: Vec<_> = command.get_envs().collect();
        envs.sort();
        assert_eq!(
            envs,
            [
                (OsStr::new("GIT_DIR"), None),
                (OsStr::new("GIT_INDEX_FILE"), None),
                (OsStr::new("GIT_WORK_TREE"), None)
            ]
        );
    }

    #[test]
    fn git_missing_from_the_path_is_an_error_that_says_so() {
        let dir = std::env::temp_dir();
        let missing = git_command("bismuth-no-such-git", &dir, &["ls-files"]);
        let error = output_of(missing, &["ls-files"]).expect_err("cannot start");
        assert!(
            error.starts_with("could not start git to list the files: "),
            "{error}"
        );
    }

    /// Runs git in `dir`, on the repository in `dir`, failing the test if it
    /// fails.
    fn git(dir: &std::path::Path, args: &[&str]) {
        let output = git_command("git", dir, args).output().expect("git starts");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn write(dir: &std::path::Path, path: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().expect("has a folder")).expect("folder made");
        std::fs::write(path, "\n").expect("written");
    }

    /// A folder removed when dropped, so a failing test leaves nothing behind.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_repository_is_listed_as_the_next_commit_would_see_it() {
        let scratch =
            Scratch(std::env::temp_dir().join(format!("bismuth-map-rows-{}", std::process::id())));
        let dir = &scratch.0;
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).expect("folder made");
        git(dir, &["init", "-q", "."]);
        // The repository's own rules for what git leaves out.
        std::fs::copy(crate::root().join(".gitignore"), dir.join(".gitignore")).expect("copied");
        write(dir, "a/src/kept.rs");
        write(dir, "a/src/gone.rs");
        git(dir, &["add", "."]);
        // Tracked but deleted on disk: the existence check would refuse a
        // row for it, so no row is asked for.
        std::fs::remove_file(dir.join("a/src/gone.rs")).expect("removed");
        // Untracked and not ignored: the next commit would pick it up.
        write(dir, "tools/new.sh");
        // Ignored: the top-level build output and the coding tool's
        // worktrees.
        write(dir, "target/debug/build/x/src/y.rs");
        write(dir, ".claude/worktrees/agent-x/README.md");
        // Not ignored: a folder named `target` further down is not the
        // build output `.gitignore` leaves out, so its files need rows.
        write(dir, "tools/x/target/out.sh");
        // A nested repository: a single folder entry.
        write(dir, "wt/src/x.rs");
        git(&dir.join("wt"), &["init", "-q", "."]);

        let files = repository_files(dir).expect("lists");
        assert_eq!(
            files,
            [
                ".gitignore",
                "a/src/kept.rs",
                "tools/new.sh",
                "tools/x/target/out.sh",
                "wt/"
            ]
        );
        assert_eq!(
            unnamed(&files, &["a/src/kept.rs"]),
            ["tools/new.sh", "tools/x/target/out.sh"]
        );

        // Not the top of a repository: refused, not an empty list.
        let error = repository_files(&dir.join("a")).expect_err("a subfolder is refused");
        assert!(
            error.contains("is not the top of a git repository"),
            "{error}"
        );
        std::fs::remove_dir_all(dir.join(".git")).expect("removed");
        std::fs::remove_dir_all(dir.join("wt/.git")).expect("removed");
        let error = repository_files(dir).expect_err("a folder outside a repository is refused");
        assert!(error.contains("git"), "{error}");
    }

    #[test]
    fn the_repository_is_listed_without_its_build_output() {
        let files = repository_files(&crate::root()).expect("lists");
        assert!(files.iter().any(|file| file == "xtask/src/map_rows.rs"));
        assert!(files.iter().any(|file| file == ".github/workflows/ci.yml"));
        assert!(
            !files
                .iter()
                .any(|file| file.starts_with("target/") || file.starts_with(".git/"))
        );
        assert!(files.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
