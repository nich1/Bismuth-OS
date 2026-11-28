//! The feature map's rule for additions: which files `docs/map.md` must
//! name, so that a file added without a row fails `cargo xtask check`.
//!
//! The map must name, in a code span:
//!
//! - every Rust file under a top-level folder's `src/`, the source of each
//!   package;
//! - every file under `tools/`, `.github/` and `.githooks/`;
//! - every folder directly under `.claude/`, whose files are many and alike
//!   (one row for the role definitions, one for the procedures).
//!
//! Everything else is left to the reader: files at the top level, test data
//! under a package's `tests/`, the documents in `docs/`, and anything inside
//! a file, such as a new function, command or feature of a package.

use std::fs;
use std::path::Path;

use crate::Result;

/// Every file under `root`, as a path relative to it with `/` between
/// names, sorted. `target` and `.git` at the top are skipped.
pub fn repository_files(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    walk(root, "", &mut files)?;
    files.sort();
    Ok(files)
}

fn walk(dir: &Path, prefix: &str, files: &mut Vec<String>) -> Result<()> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("could not list {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("could not list {}: {error}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if prefix.is_empty() && (name == "target" || name == ".git") {
            continue;
        }
        let path = format!("{prefix}{name}");
        let kind = entry
            .file_type()
            .map_err(|error| format!("could not inspect {path}: {error}"))?;
        if kind.is_dir() {
            walk(&entry.path(), &format!("{path}/"), files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// The path the map must name for the file `path`, if it must name one: the
/// file itself, or for a file under `.claude/`, its folder there.
fn needed_row(path: &str) -> Option<&str> {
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
    use super::{repository_files, unnamed};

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
