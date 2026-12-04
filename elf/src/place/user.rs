//! Plans a small static executable without mapping or executing it. This is
//! separate from kernel placement. The caller reserves the stack, guards
//! and any shared buffers outside the supplied image window.

use super::{IN_PAGE, MAX_SEGMENTS, PAGE_SIZE, Placed, Placement};
use crate::{Elf, FileType, PF_R, PF_W, PF_X, PROGRAM_HEADER_SIZE, PT_LOAD, read_u32};
use core::ops::Range;

/// End of the lower half with four-level x86-64 paging (Intel SDM,
/// volume 3A, "4-Level Paging and 5-Level Paging").
const LOWER_END: u64 = 1 << 47;

/// The result describes the same immutable bytes passed to [`plan`].
/// Zero each entire allocation before copying its segment's file bytes.
#[derive(Debug)]
pub struct Image {
    /// Virtual address of the first instruction.
    pub entry: u64,
    /// Pages and copy ranges in loadable segment order.
    pub placement: Placement,
}

/// Why a static image could not be planned.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The file exceeds the byte budget.
    FileLimit,
    /// The general reader refused the file.
    Malformed(crate::Error),
    /// The file is not a fixed-address executable.
    NotExecutable,
    /// A header is neither unused nor loadable.
    UnsupportedHeader,
    /// A segment requests permissions other than R, RX or RW.
    Permissions,
    /// The window is invalid or a page falls outside it.
    OutsideWindow,
    /// The file and memory starts differ within a page.
    PageOffsetMismatch,
    /// Two segments need the same page.
    SharedPage,
    /// Too many segments require memory.
    SegmentLimit,
    /// The total mapped pages exceed the budget.
    PageLimit,
    /// No executable file bytes cover the entry point.
    Entry,
}

/// Check file bytes before parsing and count whole image pages, including
/// zero fill. The window is half open. No part of page zero is available.
/// Only PT_NULL and PT_LOAD are supported, so the plan never silently
/// skips a request for an interpreter, dynamic linking or thread storage.
pub fn plan(
    bytes: &[u8],
    window: Range<u64>,
    max_bytes: usize,
    max_pages: u64,
) -> Result<Image, Error> {
    if bytes.len() > max_bytes {
        return Err(Error::FileLimit);
    }
    let elf = Elf::parse(bytes).map_err(Error::Malformed)?;
    if elf.file_type() != FileType::Executable {
        return Err(Error::NotExecutable);
    }
    if window.start < PAGE_SIZE || window.end > LOWER_END {
        return Err(Error::OutsideWindow);
    }
    // gABI ch. 5, "Program Header": p_type and p_flags. The general
    // reader ignores non-loadable headers and reports only the RWX bits.
    let table = bytes.get(elf.table..).ok_or(Error::UnsupportedHeader)?;
    for header in table
        .chunks_exact(PROGRAM_HEADER_SIZE)
        .take(usize::from(elf.count))
    {
        match read_u32(header, 0).map_err(Error::Malformed)? {
            0 => continue,
            PT_LOAD => {
                let flags = read_u32(header, 4).map_err(Error::Malformed)?;
                if !matches!(flags, PF_R | RX | RW) {
                    return Err(Error::Permissions);
                }
            }
            _ => return Err(Error::UnsupportedHeader),
        }
    }
    let mut placement = Placement {
        placed: [Placed::EMPTY; MAX_SEGMENTS],
        count: 0,
    };
    let entry = elf.entry();
    let mut entered = false;
    for (segment, s) in elf.segments().enumerate() {
        if s.memory_size == 0 {
            continue;
        }
        let start = s.address & IN_PAGE;
        if start != s.offset & IN_PAGE {
            return Err(Error::PageOffsetMismatch);
        }
        let page = s.address & !IN_PAGE;
        let pages = start.saturating_add(s.memory_size).div_ceil(PAGE_SIZE);
        let end = page.saturating_add(pages.saturating_mul(PAGE_SIZE));
        if page < window.start || end > window.end {
            return Err(Error::OutsideWindow);
        }
        if placement
            .segments()
            .iter()
            .any(|p| p.page < end && page <= p.last_page())
        {
            return Err(Error::SharedPage);
        }
        let slot = placement
            .placed
            .get_mut(placement.count)
            .ok_or(Error::SegmentLimit)?;
        *slot = Placed {
            segment,
            page,
            pages,
            start,
            offset: s.offset,
            file_size: s.file_size,
            flags: s.flags,
        };
        placement.count = placement.count.saturating_add(1);
        entered |= s.flags.execute
            && entry
                .checked_sub(s.address)
                .is_some_and(|offset| offset < s.file_size);
    }
    if placement.pages() > max_pages {
        return Err(Error::PageLimit);
    }
    if !entered {
        return Err(Error::Entry);
    }
    Ok(Image { entry, placement })
}

const RX: u32 = PF_R | PF_X;
const RW: u32 = PF_R | PF_W;
