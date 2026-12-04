//! Streaming directory listing and exact path lookup on generated volumes.
//! ASCII uppercase 8.3 aliases and UTF-16 long names, without normalization.

use crate::{Blocks, Error, File, Volume};

mod name;
#[cfg(test)]
mod tests;

const DEPTH: usize = 64;

/// Metadata only. Opening a reader validates the file's cluster chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    /// First cluster of a directory.
    Directory(u32),
    /// Regular file.
    File(File),
}

/// The borrowed names last for one visitor call.
#[derive(Debug)]
pub struct Entry<'a> {
    /// Long name when present, otherwise the short alias.
    pub name: &'a str,
    /// Short name with a dot only when the extension is present.
    pub alias: &'a str,
    /// Child metadata.
    pub node: Node,
}

impl<B: Blocks> Volume<B> {
    /// Visit entries in disk order. Pass the root or a listed directory cluster.
    /// False ends the listing early. Discard partial results on error. This
    /// skips volume labels, deleted records and dot directories. It does not
    /// establish uniqueness or follow any child chains.
    pub fn list(
        &mut self,
        directory: u32,
        mut visit: impl FnMut(Entry<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let mut long = name::Long::new();
        let last = self.clusters + 1;
        self.visit_chain(directory, |sector| {
            // FAT32 File System Specification 1.03, “FAT Directory Structure”.
            for slot in sector.chunks_exact(32) {
                match slot[0] {
                    0 => return Ok(false),
                    0xe5 => {
                        long.idle()?;
                        continue;
                    }
                    _ => {}
                }
                let attr = slot[11];
                if attr == 0x0f {
                    long.push(slot)?;
                    continue;
                }
                if attr & 0xc0 != 0 {
                    return Err(Error::Unsupported);
                }
                if attr & 8 != 0 {
                    long.idle()?;
                    if attr & 16 != 0 {
                        return Err(Error::Directory);
                    }
                    continue;
                }
                let first = u32::from_le_bytes([slot[26], slot[27], slot[20], slot[21]]);
                let size = u32::from_le_bytes([slot[28], slot[29], slot[30], slot[31]]);
                if &slot[..11] == b".          " || &slot[..11] == b"..         " {
                    long.idle()?;
                    if attr & 16 == 0 || size != 0 {
                        return Err(Error::Directory);
                    }
                    continue;
                }
                let node = if attr & 16 != 0 {
                    if size != 0 || !(2..=last).contains(&first) {
                        return Err(Error::Directory);
                    }
                    Node::Directory(first)
                } else {
                    if (size == 0 && first != 0) || (size != 0 && !(2..=last).contains(&first)) {
                        return Err(Error::Directory);
                    }
                    Node::File(File { first, size })
                };
                let mut short = [0; 12];
                let mut text = [0; name::MAX_UNITS * 3];
                let alias = name::short(slot, &mut short)?;
                let name = long.finish(slot, alias, &mut text)?;
                if !visit(Entry { name, alias, node })? {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        long.idle()
    }

    /// Resolve an absolute, case-sensitive path. Root is "/". No empty,
    /// dot or parent components, trailing spaces or dots, or FAT forbidden
    /// characters. At most 64 components of 255 UTF-16 units each.
    pub fn lookup(&mut self, path: &str) -> Result<Node, Error> {
        let mut node = Node::Directory(self.root());
        if path == "/" {
            return Ok(node);
        }
        if path.len() > DEPTH * (name::MAX_UNITS * 3 + 1) {
            return Err(Error::Limit);
        }
        let parts = path.strip_prefix('/').ok_or(Error::Path)?.split('/');
        for (depth, part) in parts.clone().enumerate() {
            if depth >= DEPTH || part.encode_utf16().count() > name::MAX_UNITS {
                return Err(Error::Limit);
            }
            if !name::valid_component(part) {
                return Err(Error::Path);
            }
        }
        let mut parents = [0; DEPTH];
        for (depth, part) in parts.enumerate() {
            let Node::Directory(parent) = node else {
                return Err(Error::NotDirectory);
            };
            parents[depth] = parent;
            let mut found = None;
            self.list(parent, |entry| {
                if (entry.name == part || entry.alias == part)
                    && found.replace(entry.node).is_some()
                {
                    return Err(Error::Ambiguous);
                }
                Ok(true)
            })?;
            node = found.ok_or(Error::NotFound)?;
            if let Node::Directory(child) = node
                && parents[..=depth].contains(&child)
            {
                return Err(Error::Directory);
            }
        }
        Ok(node)
    }

    /// Resolve a regular file. Use reader to validate and read its contents.
    pub fn open(&mut self, path: &str) -> Result<File, Error> {
        match self.lookup(path)? {
            Node::Directory(_) => Err(Error::IsDirectory),
            Node::File(file) => Ok(file),
        }
    }
}
