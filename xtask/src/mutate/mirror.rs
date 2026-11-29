//! The copy `cargo xtask mutate` works in. It is kept between runs, so
//! that a run after the first rebuilds only what changed, and every write
//! it makes goes through [`Mirror`], which writes nowhere but in the copy.
//!
//! Text alone cannot say where a path leads: a link on the way can send it
//! anywhere. So [`Mirror::new`] makes each folder from the `target` folder
//! down to the copy itself, refusing one that is a link, then resolves the
//! copy's real place and checks it with [`placement`]; and every write or
//! removal in the copy makes or checks each folder on the way the same way,
//! so that a file's parent is always a real folder inside the copy, and the
//! file itself is never a link. No path it writes may hold `..`.
//!
//! A link here is what [`is_link`] says: on Windows a symbolic link or any
//! other reparse point, junctions among them (`fs::symlink_metadata` does
//! not follow one, and its file attributes carry
//! `FILE_ATTRIBUTE_REPARSE_POINT`, read through
//! `std::os::windows::fs::MetadataExt`, so no `unsafe` is needed); on Linux
//! and macOS a symbolic link (`lstat`). A bind mount on Linux is not a link
//! and is not detected.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::Result;

/// Entries at the top of the copy that are its own, not the source's: its
/// build output and, for a copy of a repository, its own git folder.
const OWN: [&str; 2] = ["target", ".git"];

/// A copy of a source folder, holding exactly a list of its files.
pub struct Mirror {
    source: PathBuf,
    /// The `target` folder the copy lies in.
    target: PathBuf,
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

/// Whether `metadata`, read with [`fs::symlink_metadata`], is of a link: a
/// symbolic link anywhere, and on Windows any reparse point, which takes in
/// junctions.
pub fn is_link(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// The refusal for a link at `path`.
fn link_refused(path: &Path) -> String {
    format!(
        "will not go through {}: it is a link (a symbolic link or junction); remove it",
        path.display()
    )
}

/// Makes `base` joined with `relative` a real folder: each folder on the
/// way down from `base` (which is not checked) is made if missing, and
/// refused if it is a link or not a folder.
fn real_folders(base: &Path, relative: &Path) -> Result<()> {
    let mut at = base.to_path_buf();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(format!(
                "will not use {}: only plain names may follow {}",
                relative.display(),
                base.display()
            ));
        };
        at.push(name);
        match fs::symlink_metadata(&at) {
            Ok(metadata) if is_link(&metadata) => return Err(link_refused(&at)),
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("{} is not a folder", at.display())),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir(&at)
                    .map_err(|error| format!("could not create {}: {error}", at.display()))?;
            }
            Err(error) => return Err(format!("could not inspect {}: {error}", at.display())),
        }
    }
    Ok(())
}

/// Refuses `path` if it is a link; a missing path is fine.
pub fn not_a_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if is_link(&metadata) => Err(link_refused(path)),
        _ => Ok(()),
    }
}

/// The rule for where a copy may be, on real paths (links resolved, no
/// `.` or `..`): strictly inside the `target` folder; not the source and
/// not a folder that holds it; and inside the source only under the
/// source's own `target` folder, so never among its tracked files.
pub fn placement(source: &Path, target: &Path, copy: &Path) -> Result<()> {
    let refuse = |why: String| {
        Err(format!(
            "will not copy {} to {}: {why}",
            source.display(),
            copy.display()
        ))
    };
    if !copy.starts_with(target) || copy == target {
        return refuse(format!("it is not inside {}", target.display()));
    }
    if source.starts_with(copy) {
        return refuse("it is the source or holds it".into());
    }
    if copy.starts_with(source) && !copy.starts_with(source.join("target")) {
        return refuse("it is inside the source, outside its `target` folder".into());
    }
    Ok(())
}

impl Mirror {
    /// A copy of `source` in `copy`, which must lie inside the folder
    /// `target`. Makes each folder from `target` down to `copy`, refusing
    /// a link anywhere on that way or a `..` in either path, then checks
    /// the real paths with [`placement`], so that no write through the
    /// mirror can reach the source's files. `target` itself may be a link.
    pub fn new(source: &Path, target: &Path, copy: &Path) -> Result<Mirror> {
        for path in [target, copy] {
            if path.components().any(|part| part == Component::ParentDir) {
                return Err(format!("will not use {}: it holds `..`", path.display()));
            }
        }
        let below = copy.strip_prefix(target).map_err(|_| {
            format!(
                "will not copy to {}: it is not inside {}",
                copy.display(),
                target.display()
            )
        })?;
        fs::create_dir_all(target)
            .map_err(|error| format!("could not create {}: {error}", target.display()))?;
        real_folders(target, below)?;
        let real = |path: &Path| {
            path.canonicalize()
                .map_err(|error| format!("could not resolve {}: {error}", path.display()))
        };
        placement(&real(source)?, &real(target)?, &real(copy)?)?;
        Ok(Mirror {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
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

    /// Checks again that no link has appeared from `target` down to the
    /// copy.
    fn check_place(&self) -> Result<()> {
        let below = self
            .copy
            .strip_prefix(&self.target)
            .map_err(|_| format!("{} moved", self.copy.display()))?;
        real_folders(&self.target, below)
    }

    /// The copy's own folder `name` (`target` or `.git`), refused if it is
    /// a link; made as a real folder if `make`.
    pub fn own_folder(&self, name: &str, make: bool) -> Result<PathBuf> {
        if !OWN.contains(&name) {
            return Err(format!("{name} is not one of the copy's own folders"));
        }
        let path = self.copy.join(name);
        if make {
            real_folders(&self.copy, Path::new(name))?;
        } else {
            not_a_link(&path)?;
        }
        Ok(path)
    }

    /// [`Mirror::path`], refused for a path that would leave the copy or
    /// land in its own folders; makes its folders, refusing a link among
    /// them or as the file itself.
    fn checked_path(&self, relative: &str) -> Result<PathBuf> {
        let first = relative.split('/').next().unwrap_or("");
        if !is_relative_inside(relative) || OWN.contains(&first) {
            return Err(format!("will not write {relative:?} in the copy"));
        }
        if let Some(folder) = Path::new(relative).parent() {
            real_folders(&self.copy, folder)?;
        }
        let path = self.path(relative);
        not_a_link(&path)?;
        Ok(path)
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
    /// leave the copy, that would land in its own folders, or that has a
    /// link on its way.
    pub fn write(&self, relative: &str, bytes: &[u8]) -> Result<bool> {
        let path = self.checked_path(relative)?;
        if fs::read(&path).is_ok_and(|held| held == bytes) {
            return Ok(false);
        }
        fs::write(&path, bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        Ok(true)
    }

    /// Makes the copy hold exactly `files` of the source (paths relative to
    /// it, with `/` between names), as they are in the source now: writes
    /// each that is missing or differs, leaves alone each that is the same
    /// (so its time stamp, and the build of it, stay), and removes every
    /// other file but the copy's own folders. Stops at a link in the copy
    /// rather than follow or remove it.
    pub fn refresh(&self, files: &[String]) -> Result<Refreshed> {
        self.check_place()?;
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
                let path = self.checked_path(&file)?;
                fs::remove_file(&path)
                    .map_err(|error| format!("could not remove {}: {error}", path.display()))?;
                removed += 1;
            }
        }
        Ok(Refreshed { written, removed })
    }
}

/// Adds to `out` the files under `folder`, whose path in the copy is
/// `prefix`, leaving out the entries named in `skip` at the top. Fails at a
/// link, which it neither follows nor lists.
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
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|error| format!("could not inspect {}: {error}", entry.path().display()))?;
        if is_link(&metadata) {
            return Err(link_refused(&entry.path()));
        }
        if metadata.is_dir() {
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
