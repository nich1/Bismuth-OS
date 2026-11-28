//! The copy `cargo xtask mutate` works in. It is kept between runs, so
//! that a run after the first rebuilds only what changed, and every write
//! it makes goes through [`Mirror`], which writes nowhere but in the copy.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::Result;

/// Entries at the top of the copy that are its own, not the source's: its
/// build output and, for a copy of a repository, its own git folder.
const OWN: [&str; 2] = ["target", ".git"];

/// A copy of a source folder, holding exactly a list of its files.
pub struct Mirror {
    source: PathBuf,
    copy: PathBuf,
}

/// What a refresh changed.
#[derive(Debug, PartialEq, Eq)]
pub struct Refreshed {
    /// Files written because they were missing or differed.
    pub written: usize,
    /// Files removed because the source no longer has them.
    pub removed: usize,
}

/// Whether `path` names a file inside a folder, with no `..` or root in it.
fn is_relative_inside(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

impl Mirror {
    /// A copy of `source` in `copy`. Refused unless `copy` lies in a folder
    /// named `target` and is neither `source` nor a folder that holds it,
    /// nor inside it other than under its `target` folder, so that no write
    /// through the mirror can reach the source's files.
    pub fn new(source: &Path, copy: &Path) -> Result<Mirror> {
        let in_target = copy
            .components()
            .any(|part| part == Component::Normal("target".as_ref()));
        let holds_source = source.starts_with(copy);
        let inside_source = copy.starts_with(source) && !copy.starts_with(source.join("target"));
        if !in_target || holds_source || inside_source {
            return Err(format!(
                "will not copy {} to {}: the copy must be in a `target` folder, apart from the \
                 source",
                source.display(),
                copy.display()
            ));
        }
        Ok(Mirror {
            source: source.to_path_buf(),
            copy: copy.to_path_buf(),
        })
    }

    /// The copy's folder.
    pub fn root(&self) -> &Path {
        &self.copy
    }

    /// Where the copy of the source file `relative` is.
    pub fn path(&self, relative: &str) -> PathBuf {
        self.copy.join(relative)
    }

    /// [`Mirror::path`], refused for a path that would leave the copy or
    /// land in its own folders.
    fn checked_path(&self, relative: &str) -> Result<PathBuf> {
        let first = relative.split('/').next().unwrap_or("");
        if !is_relative_inside(relative) || OWN.contains(&first) {
            return Err(format!("will not write {relative:?} in the copy"));
        }
        Ok(self.path(relative))
    }

    /// Writes the copy's file `relative` again with the bytes it holds, so
    /// that the next build takes it as changed.
    pub fn touch(&self, relative: &str) -> Result<()> {
        let path = self.checked_path(relative)?;
        let bytes = fs::read(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        fs::write(&path, bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }

    /// Writes `bytes` as the copy's file `relative`, unless it already holds
    /// exactly them. Returns whether it wrote. Refuses a path that would
    /// leave the copy, or that would land in its own folders.
    pub fn write(&self, relative: &str, bytes: &[u8]) -> Result<bool> {
        let path = self.checked_path(relative)?;
        if fs::read(&path).is_ok_and(|held| held == bytes) {
            return Ok(false);
        }
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)
                .map_err(|error| format!("could not create {}: {error}", folder.display()))?;
        }
        fs::write(&path, bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        Ok(true)
    }

    /// Makes the copy hold exactly `files` of the source (paths relative to
    /// it, with `/` between names), as they are in the source now: writes
    /// each that is missing or differs, leaves alone each that is the same
    /// (so its time stamp, and the build of it, stay), and removes every
    /// other file but the copy's own folders.
    pub fn refresh(&self, files: &[String]) -> Result<Refreshed> {
        fs::create_dir_all(&self.copy)
            .map_err(|error| format!("could not create {}: {error}", self.copy.display()))?;
        let mut written = 0;
        for file in files {
            let from = self.source.join(file);
            let bytes = fs::read(&from)
                .map_err(|error| format!("could not read {}: {error}", from.display()))?;
            if self.write(file, &bytes)? {
                written += 1;
            }
        }
        let wanted: BTreeSet<&str> = files.iter().map(String::as_str).collect();
        let mut held = Vec::new();
        list_files(&self.copy, "", &OWN, &mut held)?;
        let mut removed = 0;
        for file in held {
            if !wanted.contains(file.as_str()) {
                let path = self.path(&file);
                fs::remove_file(&path)
                    .map_err(|error| format!("could not remove {}: {error}", path.display()))?;
                removed += 1;
            }
        }
        Ok(Refreshed { written, removed })
    }
}

/// Adds to `out` the files under `folder`, whose path in the copy is
/// `prefix`, leaving out the entries named in `skip` at the top.
fn list_files(folder: &Path, prefix: &str, skip: &[&str], out: &mut Vec<String>) -> Result<()> {
    let entries = fs::read_dir(folder)
        .map_err(|error| format!("could not list {}: {error}", folder.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("could not list {}: {error}", folder.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if prefix.is_empty() && skip.contains(&name.as_str()) {
            continue;
        }
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let kind = entry
            .file_type()
            .map_err(|error| format!("could not inspect {}: {error}", entry.path().display()))?;
        if kind.is_dir() {
            list_files(&entry.path(), &relative, &[], out)?;
        } else {
            out.push(relative);
        }
    }
    Ok(())
}

/// Every file under `folder`, as paths relative to it with `/` between
/// names, sorted: the list for a source that is not a git repository, such
/// as the test fixture.
#[cfg(test)]
pub fn all_files(folder: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    list_files(folder, "", &[], &mut out)?;
    out.sort();
    Ok(out)
}
