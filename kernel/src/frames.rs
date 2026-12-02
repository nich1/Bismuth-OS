//! What the kernel decides about free memory, apart from the memory itself:
//! which ranges of the hand-off's regions go to the frame tracker
//! (`bismuth-frames`), what is held back below 1 MiB, where the block that
//! holds the kernel's copy of the regions and the tracker's bitmap goes, the
//! counts the tracker must then report, and the leak test that allocates,
//! writes, reads back and frees frames (`docs/kernel.md`, "Free memory").
//! `kernel/src/main.rs` lends the memory through `physical`.
//!
//! The rules:
//!
//! - Only memory the hand-off lists as usable goes to the tracker: never
//!   boot-services memory (the firmware's lower address tables and its
//!   interrupt table are there while the kernel runs on the boot stage's
//!   tables), loader memory (the hand-off window among it), the kernel's
//!   own, firmware runtime, ACPI, device, persistent or reserved memory.
//! - Usable memory below 1 MiB ([`HELD_BELOW`]) is held back, all of it:
//!   frame 0 among it, and the low pages starting the other processors will
//!   need. QEMU's firmware lists 0 to 0xA0000 as usable: 160 pages.
//! - The tracker covers the frames from the first usable frame it is given
//!   to the end of the last; the gaps between regions are covered but never
//!   made usable, so they are never handed out. Regions are used, never the
//!   map's 2 MiB blocks, which can hold bytes that are not memory.
//! - The block (the copy of the regions, then the bitmap, in whole pages)
//!   goes at the start of the first range, in address order, that holds it
//!   whole. Its frames are made usable alone first and allocated, so they
//!   are in use, and no allocation can ever hand them out.
//!
//! Who may use a frame is a type's job, not a comment's. The tracker is
//! kept inside [`Frames`], which hands out a [`Frame`] for each frame it
//! allocates: the frame's only token, neither `Copy` nor `Clone`, and taken
//! back by [`Frames::free`], which consumes it. The one other place a token
//! is made is [`Chain::pop`], which makes one again only for a frame whose
//! token the chain took and has not given back, as its own record says: an
//! address read back from memory is data, never a token by itself. So
//! whoever holds a frame's token is the frame's one user, and the kernel's
//! lenders lend a frame's memory only for its token (`FrameMemory`), or
//! for a table frame whose token [`TableFrames`] keeps for good; the leak
//! test's lender also refuses any frame outside what the tracker covers or
//! in the block ([`lendable`]), a last check should a token ever be wrong.
//! That holds only if there is one tracker over the memory: [`build`] is
//! the one way to make a [`Frames`], and it takes the [`Setup`] that
//! [`setup`] gives once, guarded by an atomic flag. The kernel's record of
//! table frames lives in a static, lent once ([`table_frames`]); a second
//! record would start empty, and could never hold a token the first holds,
//! since tokens are made once. The token lives here, in the kernel,
//! not in the `bismuth-frames` library: what makes it the frame's only one
//! is that the kernel has one tracker and lends memory only through it,
//! which the library cannot know; the library keeps working on addresses
//! and refusing a double free, which the kernel's [`Frames::free`] reports.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom.

// `xtask` tests the decisions; some helpers only the kernel calls.
#![cfg_attr(test, allow(dead_code))]

use core::sync::atomic::{AtomicBool, Ordering};

use bismuth_frames::{Counts, Error as TrackerError, Tracker, bitmap_words};
use bismuth_handoff::{Kind, PAGE_SIZE, Region};

use crate::lend::LendOnce;
use crate::space::Ranges;

/// The most regions the kernel copies out of the hand-off: QEMU's machines
/// list 40 to 43. A structure listing more is refused, not cut short.
pub const MAX_REGIONS: u64 = 256;
/// Usable memory below this address is held back from the tracker.
pub const HELD_BELOW: u64 = 0x10_0000;
/// Words of the block one copied region takes: its start, its pages and its
/// kind's number.
pub const REGION_WORDS: u64 = 3;
/// How many frames the leak test allocates: more than the first usable range
/// above 1 MiB holds on QEMU's machines (1792 pages less the block), so the
/// allocations cross the gaps between regions.
pub const LEAK_FRAMES: u64 = 2048;
/// Words in a frame.
pub const FRAME_WORDS: usize = 512;

/// A way the kernel cannot track its free memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramesError {
    /// The hand-off lists this many regions, more than [`MAX_REGIONS`].
    TooManyRegions(u64),
    /// The region starting here starts before the end of the one before it.
    Unsorted(u64),
    /// No usable memory is listed at or above [`HELD_BELOW`].
    NoUsable,
    /// No usable range holds the block, this many pages, whole.
    NoRoom(u64),
    /// The block at this physical address may not be lent: it is not all
    /// usable memory inside the map's reach.
    NotLent(u64),
    /// The tracker refused a call for the range or frame at this address.
    Refused(TrackerError, u64),
    /// Allocating the block's frames handed out another frame than this
    /// one of the block.
    NotInPlace(u64),
    /// The running counts are not the ones the plan expects.
    Counts,
    /// A recount of the bitmap differs from the running counts.
    Recount,
    /// The tracker was set up before: [`setup`] gives its [`Setup`] once.
    Again,
}

/// A number an error line ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    /// A count, printed in decimal.
    Count(u64),
    /// A physical address, printed in hexadecimal.
    Address(u64),
}

/// What went wrong, as the text after `BISMUTH KERNEL FRAMES ERROR: `, and
/// the number to print after it, if there is one.
pub fn reason(error: FramesError) -> (&'static str, Option<Value>) {
    match error {
        FramesError::TooManyRegions(count) => (
            "the hand-off lists more regions than the kernel copies (256):",
            Some(Value::Count(count)),
        ),
        FramesError::Unsorted(at) => ("the regions are out of order at", Some(Value::Address(at))),
        FramesError::NoUsable => ("no usable memory at or above 1 MiB", None),
        FramesError::NoRoom(pages) => (
            "no usable range holds the copy of the regions and the bitmap, pages:",
            Some(Value::Count(pages)),
        ),
        FramesError::NotLent(at) => (
            "the block is not usable memory at",
            Some(Value::Address(at)),
        ),
        FramesError::Refused(error, at) => (
            match error {
                TrackerError::Unaligned => "the tracker requires a 4 KiB aligned address at",
                TrackerError::Empty => "the tracker refused a range with zero pages at",
                TrackerError::Overflow => "the tracker refused an overflowing range at",
                TrackerError::BitmapTooSmall => "the tracker's bitmap is too small at",
                TrackerError::OutOfRange => "the address or range is outside the tracker at",
                TrackerError::Overlap => "the range overlaps usable frames in the tracker at",
                TrackerError::InUse => "the range contains a frame in use in the tracker at",
                TrackerError::NotInUse => "the frame is not in use in the tracker at",
            },
            Some(Value::Address(at)),
        ),
        FramesError::NotInPlace(at) => (
            "the block's frame was not handed out at",
            Some(Value::Address(at)),
        ),
        FramesError::Counts => ("the counts are not the ones expected", None),
        FramesError::Recount => ("the recount differs from the counts", None),
        FramesError::Again => ("the frame tracker is set up already", None),
    }
}

/// A frame of 4 KiB the tracker handed out, and the only token for it:
/// not `Copy` or `Clone`, made only by [`Frames::allocate`] (and by
/// [`Chain::pop`], again, only for a frame whose token [`Chain::push`]
/// took and the chain has not given back, never from an address memory
/// reads back alone), and consumed by [`Frames::free`]. Lending the
/// frame's memory takes it.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    address: u64,
}

impl Frame {
    /// The frame's physical address.
    pub fn address(&self) -> u64 {
        self.address
    }
}

/// The kernel's frame tracker: the library's tracker, reached only through
/// tokens. Made only by [`build`].
pub struct Frames<'a> {
    tracker: Tracker<'a>,
}

impl<'a> Frames<'a> {
    /// The lowest free frame, now in use, and its token; `None` if no frame
    /// is free.
    pub fn allocate(&mut self) -> Option<Frame> {
        self.tracker.allocate().map(|address| Frame { address })
    }

    /// Gives `frame` back, consuming its token. The library refuses a frame
    /// that is not in use, which a token from this tracker never is; the
    /// refusal is passed on, and the token is gone either way.
    pub fn free(&mut self, frame: Frame) -> Result<(), TrackerError> {
        self.tracker.free(frame.address)
    }

    /// The counts, from running totals.
    pub fn counts(&self) -> Counts {
        self.tracker.counts()
    }

    /// The counts, recounted from every bit of the bitmap.
    pub fn recount(&self) -> Counts {
        self.tracker.recount()
    }

    /// Frames around a tracker of a test's own, for the tests of other
    /// files.
    #[cfg(test)]
    pub fn wrap(tracker: Tracker<'a>) -> Self {
        Frames { tracker }
    }
}

/// Leave to set the tracker up: [`setup`] gives it once, and [`build`]
/// consumes it. Not `Copy` or `Clone`.
pub struct Setup {
    _once: (),
}

#[cfg(test)]
impl Setup {
    /// Leave for a test's own tracker, which covers no real memory.
    pub fn for_test() -> Setup {
        Setup { _once: () }
    }
}

/// A flag that gives a [`Setup`] the first time it is taken, and never
/// again.
struct Once {
    taken: AtomicBool,
}

impl Once {
    const fn new() -> Once {
        Once {
            taken: AtomicBool::new(false),
        }
    }

    /// The [`Setup`], the first time; `None` every time after.
    fn take(&self) -> Option<Setup> {
        (!self.taken.swap(true, Ordering::AcqRel)).then_some(Setup { _once: () })
    }
}

/// The flag behind [`setup`].
static SETUP: Once = Once::new();

/// Leave to set up the kernel's frame tracker: given once for as long as
/// the kernel runs, `None` after, so the block is lent and a [`Frames`]
/// made at most once.
pub fn setup() -> Option<Setup> {
    SETUP.take()
}

/// How many separate runs of frames [`TableFrames`] records: the tracker
/// hands out the lowest free frame, so the kernel's table frames mostly
/// lie side by side, one run under QEMU.
pub const TABLE_RUNS: usize = 16;

/// The frames the kernel's own address tables live in, their tokens kept
/// for good: a table stays in use for as long as the kernel runs, so its
/// frame is never freed or lent for anything else. Records them as runs of
/// neighbouring frames, at most [`TABLE_RUNS`]. Not `Copy` or `Clone`: it
/// keeps tokens, and a copy would be a second record of them.
#[derive(Debug, PartialEq, Eq)]
pub struct TableFrames {
    kept: Ranges<TABLE_RUNS>,
}

impl TableFrames {
    /// No table frames.
    pub const fn new() -> TableFrames {
        TableFrames {
            kept: Ranges::new(),
        }
    }

    /// Keeps `frame`'s token for good and gives its address, or gives the
    /// token back if the record has no room for it: it joins no run and
    /// every entry is in use.
    pub fn keep(&mut self, frame: Frame) -> Result<u64, Frame> {
        let address = frame.address;
        match self.kept.add(address, address + PAGE_SIZE) {
            Ok(()) => Ok(address),
            Err(_) => Err(frame),
        }
    }

    /// Whether the frame at `address` is one of the kernel's tables.
    pub fn holds(&self, address: u64) -> bool {
        self.kept.holds(address)
    }

    /// How many runs of frames are recorded.
    #[cfg(test)]
    pub fn runs(&self) -> usize {
        self.kept.entries()
    }
}

/// The kernel's record of its table frames, in static memory rather than
/// in `kernel_main`'s frame. All its bytes are zero, so it costs no bytes
/// of the kernel's file, only its 264 zeroed bytes of the writable segment.
static TABLE_FRAMES: LendOnce<TableFrames> = LendOnce::new(TableFrames::new());

/// The kernel's record of its table frames, the first time it is asked
/// for; `None` every time after.
pub fn table_frames() -> Option<&'static mut TableFrames> {
    TABLE_FRAMES.take()
}

/// Where everything goes, decided from the regions alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// How many regions there are.
    pub regions: u64,
    /// The first frame the tracker covers, and how many it covers.
    pub base: u64,
    pub covered: u64,
    /// Usable pages below [`HELD_BELOW`], held back.
    pub held: u64,
    /// Where the block goes and how many pages it takes: the copy of the
    /// regions, [`REGION_WORDS`] each, then the bitmap.
    pub block: u64,
    pub block_pages: u64,
    /// The counts the tracker must report once built.
    pub expected: Counts,
}

impl Plan {
    /// The words of the block before the bitmap: the copy of the regions.
    pub fn region_words(&self) -> u64 {
        self.regions * REGION_WORDS
    }

    /// All the words of the block.
    pub fn block_words(&self) -> u64 {
        self.block_pages * (PAGE_SIZE / 8)
    }
}

/// Whether the leak test's lender may lend the frame at `address`: only
/// inside what the tracker covers, and never in the block. A last check
/// should a token ever be wrong, so that a loan is never frame 0 (held
/// back below [`HELD_BELOW`], so outside what is covered) or the bitmap and
/// the copy of the regions. Counted in pages from each range's start, so
/// that no range's end is worked out: one that ends at the top of the
/// address range, which no boot makes, cannot overflow.
pub fn lendable(plan: &Plan, address: u64) -> bool {
    let inside = |start: u64, pages: u64| {
        address
            .checked_sub(start)
            .is_some_and(|offset| offset / PAGE_SIZE < pages)
    };
    inside(plan.base, plan.covered) && !inside(plan.block, plan.block_pages)
}

/// The ranges of `regions` that go to the tracker, as a start and a number
/// of pages: each usable region, less what lies below [`HELD_BELOW`].
pub fn tracked(regions: impl Iterator<Item = Region>) -> impl Iterator<Item = (u64, u64)> {
    regions
        .filter(|region| region.kind == Kind::Usable)
        .filter_map(|region| {
            let start = region.start.max(HELD_BELOW);
            let end = region.end();
            (end > start).then(|| (start, (end - start) / PAGE_SIZE))
        })
}

/// The usable pages of `regions` below [`HELD_BELOW`].
pub fn held(regions: impl Iterator<Item = Region>) -> u64 {
    regions
        .filter(|region| region.kind == Kind::Usable)
        .map(|region| {
            let end = region.end().min(HELD_BELOW);
            end.saturating_sub(region.start) / PAGE_SIZE
        })
        .fold(0, u64::saturating_add)
}

/// Decides, from the hand-off's `regions`, what the tracker covers, what
/// goes to it, and where the block goes. Refuses more than [`MAX_REGIONS`]
/// regions, regions out of order or overlapping, no usable memory to track,
/// and a block no single usable range holds. Neighbouring usable regions
/// are not joined to hold the block; the boot stage's builder merges them
/// anyway. `regions` gives the regions afresh each time it is called.
pub fn plan<I: Iterator<Item = Region>>(regions: impl Fn() -> I) -> Result<Plan, FramesError> {
    let mut count = 0u64;
    let mut previous_end = 0;
    for region in regions() {
        count += 1;
        if count > MAX_REGIONS {
            return Err(FramesError::TooManyRegions(regions().count() as u64));
        }
        if region.start < previous_end {
            return Err(FramesError::Unsorted(region.start));
        }
        previous_end = region.end();
    }
    let (mut base, mut end, mut usable) = (None, 0, 0u64);
    for (start, pages) in tracked(regions()) {
        base.get_or_insert(start);
        end = start + pages * PAGE_SIZE;
        usable += pages;
    }
    let base = base.ok_or(FramesError::NoUsable)?;
    let covered = (end - base) / PAGE_SIZE;
    // At most 256 regions and 2^40 frames below 2^52: no overflow.
    let words = count * REGION_WORDS + bitmap_words(covered);
    let block_pages = (words * 8).div_ceil(PAGE_SIZE);
    let block = tracked(regions())
        .find(|&(_, pages)| pages >= block_pages)
        .map(|(start, _)| start)
        .ok_or(FramesError::NoRoom(block_pages))?;
    Ok(Plan {
        regions: count,
        base,
        covered,
        held: held(regions()),
        block,
        block_pages,
        expected: Counts {
            covered,
            usable,
            free: usable - block_pages,
            in_use: block_pages,
        },
    })
}

/// The kernel's copy of the regions, in the block.
#[derive(Debug, Clone, Copy)]
pub struct Copied<'a> {
    words: &'a [[u64; 3]],
}

impl<'a> Copied<'a> {
    /// Copies `regions` into `words`, three words each, and gives the copy.
    /// Refuses more regions than `words` holds, as
    /// [`FramesError::TooManyRegions`]; [`plan`] sizes the block for them.
    pub fn store(
        regions: impl Iterator<Item = Region>,
        words: &'a mut [u64],
    ) -> Result<Copied<'a>, FramesError> {
        let (chunks, _) = words.as_chunks_mut::<3>();
        let mut stored = 0;
        let mut regions = regions;
        for (slot, region) in chunks.iter_mut().zip(regions.by_ref()) {
            *slot = [region.start, region.pages, u64::from(region.kind.number())];
            stored += 1;
        }
        let more = regions.count() as u64;
        if more > 0 {
            return Err(FramesError::TooManyRegions(stored as u64 + more));
        }
        let chunks: &'a [[u64; 3]] = chunks;
        Ok(Copied {
            words: chunks.get(..stored).unwrap_or_default(),
        })
    }

    /// The regions, as they were copied.
    pub fn regions(&self) -> impl Iterator<Item = Region> + Clone + use<'a> {
        self.words.iter().map(|&[start, pages, kind]| Region {
            start,
            pages,
            // Written from a `Kind`'s own number, so it reads back the same.
            kind: Kind::from_number(kind as u32),
        })
    }
}

/// A tracker of the frames `plan` covers in `bitmap`, given every tracked
/// range of `regions`, with the block's frames in use: they are made usable
/// on their own first and allocated, so each must come back at its place.
/// Then the counts, running and recounted, must be the plan's. The block's
/// frames are allocated as addresses, with no token, so nothing can ever
/// lend them. Takes `setup`, so it makes at most one [`Frames`] in the
/// kernel.
pub fn build<'a>(
    setup: Setup,
    plan: &Plan,
    regions: impl Iterator<Item = Region>,
    bitmap: &'a mut [u64],
) -> Result<Frames<'a>, FramesError> {
    let Setup { _once: () } = setup;
    let refused = |at: u64| move |error: TrackerError| FramesError::Refused(error, at);
    let mut tracker = Tracker::new(bitmap, plan.base, plan.covered).map_err(refused(plan.base))?;
    tracker
        .add_usable(plan.block, plan.block_pages)
        .map_err(refused(plan.block))?;
    for page in 0..plan.block_pages {
        let wanted = plan.block + page * PAGE_SIZE;
        if tracker.allocate() != Some(wanted) {
            return Err(FramesError::NotInPlace(wanted));
        }
    }
    for (start, pages) in tracked(regions) {
        // The block is at the start of its range: the rest of it. A range
        // that does not hold it is given whole, and the tracker refuses it.
        let (start, pages) = match pages.checked_sub(plan.block_pages) {
            Some(rest) if start == plan.block => (start + plan.block_pages * PAGE_SIZE, rest),
            _ => (start, pages),
        };
        if pages > 0 {
            tracker.add_usable(start, pages).map_err(refused(start))?;
        }
    }
    if tracker.counts() != plan.expected {
        return Err(FramesError::Counts);
    }
    if tracker.recount() != tracker.counts() {
        return Err(FramesError::Recount);
    }
    Ok(Frames { tracker })
}

/// The usable regions of `regions` cut to at most `pages` pages each, for
/// the `frames-no-room` kernel: a hand-off whose usable memory is in pieces
/// too small for the block.
pub fn cut(region: Region, pages: u64) -> Region {
    if region.kind == Kind::Usable {
        Region {
            pages: region.pages.min(pages),
            ..region
        }
    } else {
        region
    }
}

/// Frames lent for the leak test to write and read.
pub trait FrameMemory {
    /// The words of `frame`, lent for as long as its token is, or `None`
    /// if they may not be lent. Taking the token, borrowed mutably, is what
    /// makes the loan its holder's alone.
    fn frame<'f>(&'f mut self, frame: &'f mut Frame) -> Option<&'f mut [u64; FRAME_WORDS]>;
}

/// How many separate runs of frames a [`Chain`] records: the leak test's
/// frames are the lowest free ones, so they lie in runs between the gaps of
/// the regions, four on QEMU's machines.
pub const CHAIN_RUNS: usize = 16;

/// Tokens kept with no heap: a stack of frames, each holding in its word
/// 0 the address of the frame pushed before it, [`NONE`] in the first
/// one's. Pushing takes a token and writes the link; popping reads the
/// link of the frame on top and gives its token back.
///
/// A link read back is data, not a token: memory that does not read back
/// what was written, which is what the leak test looks for, can hold any
/// address there. So the chain keeps its own record of the frames it took,
/// as runs of neighbouring frames, at most [`CHAIN_RUNS`], and makes a
/// token from a link only for a frame it took and has not given back. It
/// fills first and then empties: each frame pushed lies above every frame
/// taken before it (the tracker hands out the lowest free frame, so the
/// leak test's do), and once a frame is popped no frame is pushed. So the
/// frames on the chain rise from the first to the top, and every frame
/// popped lies at or above the one being popped: a link is followed only
/// if it is on a page, below the frame it was read from, and in the
/// record, which makes it a frame the chain still holds. Any other link is
/// refused ([`LeakError::Chain`]) and never followed; the frames still on
/// the chain are then out of reach for good, and stay in use in the
/// tracker: a leak, reported, never a frame lent twice. A link to a frame
/// further down is followed, and the frames it skips are left the same
/// way: the chain then runs out with frames left, which is refused too.
pub struct Chain {
    head: Option<Frame>,
    length: u64,
    taken: Ranges<CHAIN_RUNS>,
    emptying: bool,
    broken: Option<u64>,
}

impl Chain {
    /// No frames.
    pub const fn new() -> Chain {
        Chain {
            head: None,
            length: 0,
            taken: Ranges::new(),
            emptying: false,
            broken: None,
        }
    }

    /// Takes `frame`, writing into its word 0 the address of the frame on
    /// top, or gives it back with the reason: [`LeakError::NotKept`] if it
    /// does not lie above every frame taken before, a frame has been popped
    /// already, or the record has no room for it; [`LeakError::NotLent`] if
    /// its memory may not be lent. The chain does not change when it is
    /// given back.
    pub fn push(
        &mut self,
        memory: &mut impl FrameMemory,
        mut frame: Frame,
    ) -> Result<(), (LeakError, Frame)> {
        let address = frame.address;
        let end = address.checked_add(PAGE_SIZE).unwrap_or(address);
        let above = self.taken.overlap(address, u64::MAX).is_none();
        if self.emptying || !above {
            return Err((LeakError::NotKept(address), frame));
        }
        let link = self.head.as_ref().map_or(NONE, Frame::address);
        let Some(words) = memory.frame(&mut frame) else {
            return Err((LeakError::NotLent(address), frame));
        };
        if let Some(first) = words.first_mut() {
            *first = link;
        }
        // Recorded only once its link is written: a frame given back is
        // never in the record.
        if self.taken.add(address, end).is_err() {
            return Err((LeakError::NotKept(address), frame));
        }
        // The token below goes: its address is in the new top's word 0,
        // and the record holds it, so `pop` makes it again from there.
        self.head = Some(frame);
        self.length += 1;
        Ok(())
    }

    /// The token of the frame on top, taken out, or `None` if the chain is
    /// empty; refused when its memory may not be lent
    /// ([`LeakError::NotLent`]). Its link must be what the frames left call
    /// for: while some are left, a frame below this one that the chain
    /// took, [`NONE`] in the last. If it is not, the frame's own token is
    /// still given, so that its words can be checked, but the link is not
    /// followed: this and every later call is refused
    /// ([`LeakError::Chain`], with the link), and the frames left are out
    /// of reach, the chain giving no token for them.
    pub fn pop(&mut self, memory: &mut impl FrameMemory) -> Result<Option<Frame>, LeakError> {
        if let Some(link) = self.broken {
            return Err(LeakError::Chain(link));
        }
        let Some(mut frame) = self.head.take() else {
            return Ok(None);
        };
        self.emptying = true;
        self.length -= 1;
        let address = frame.address;
        let words = memory
            .frame(&mut frame)
            .ok_or(LeakError::NotLent(address))?;
        let link = words.first().copied().unwrap_or(NONE);
        let left = self.length > 0;
        // `NONE` is not on a page, so it is never a frame's address.
        let fits = if left {
            link.is_multiple_of(PAGE_SIZE) && link < address && self.taken.holds(link)
        } else {
            link == NONE
        };
        if !fits {
            self.broken = Some(link);
        } else if left {
            // A frame the chain took (the record holds it) and has not
            // given back (every frame popped lies at or above `address`),
            // so its token is the one `push` took.
            self.head = Some(Frame { address: link });
        }
        Ok(Some(frame))
    }

    /// How many frames the chain holds.
    #[cfg(test)]
    pub fn held(&self) -> u64 {
        self.length
    }
}

/// A way the leak test failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeakError {
    /// The tracker had no free frame left after this many allocations.
    OutOfFrames(u64),
    /// The frame at this address could not be lent.
    NotLent(u64),
    /// What was written to the frame at this address did not read back.
    Changed(u64),
    /// Freeing the frame at this address was refused.
    NotFreed(u64),
    /// The frames written do not link back to the first one: the chain
    /// ends early, or at this address, which is no frame the chain holds.
    /// The frames left on it stay in use.
    Chain(u64),
    /// The chain could not take the frame at this address: it lies below
    /// one taken before, or the chain's record is full.
    NotKept(u64),
    /// With the frames allocated, the counts are not the ones before less
    /// them.
    During,
    /// With the frames freed, the counts are not the ones before.
    After,
    /// A recount of the bitmap differs from the running counts.
    Recount,
}

/// What went wrong, as the text after `BISMUTH KERNEL LEAK TEST ERROR: `,
/// and the number to print after it, if there is one.
pub fn leak_reason(error: LeakError) -> (&'static str, Option<Value>) {
    match error {
        LeakError::OutOfFrames(count) => ("no free frame after", Some(Value::Count(count))),
        LeakError::NotLent(at) => ("a frame may not be written at", Some(Value::Address(at))),
        LeakError::Changed(at) => ("a frame did not read back at", Some(Value::Address(at))),
        LeakError::NotFreed(at) => ("freeing a frame was refused at", Some(Value::Address(at))),
        LeakError::Chain(at) => (
            "the frames do not link back, those left stay in use, at",
            Some(Value::Address(at)),
        ),
        LeakError::NotKept(at) => (
            "the chain cannot keep the frame at",
            Some(Value::Address(at)),
        ),
        LeakError::During => ("the counts with the frames allocated are wrong", None),
        LeakError::After => ("the counts after freeing differ from before", None),
        LeakError::Recount => ("the recount differs from the counts", None),
    }
}

/// What the leak test saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leak {
    /// The frames allocated and freed.
    pub frames: u64,
    /// The counts before, with the frames allocated, after, and recounted
    /// after.
    pub before: Counts,
    pub during: Counts,
    pub after: Counts,
    pub recount: Counts,
}

/// No frame: the link in the first frame written. Not on a page, so never a
/// frame's address.
const NONE: u64 = u64::MAX;

/// The word written at `index` (from 1) of the frame at `address`:
/// different for every word and frame.
pub fn pattern(address: u64, index: u64) -> u64 {
    0x1EA4_0000_0000_0000 ^ address.rotate_left(13) ^ index
}

/// Allocates `count` frames from `frames`, writes each through `memory` (in
/// word 0 the address of the frame allocated before it, which is how the
/// [`Chain`] keeps their tokens, in the rest [`pattern`]), then from the
/// last back to the first reads every word back and frees the frame. The
/// counts with the frames allocated must be the ones before less them, and
/// after, both running and recounted, the ones before. Two addresses that
/// reach the same memory show: the earlier one's words read back as the
/// later one's. A frame handed out twice shows too: the chain refuses to
/// keep it the second time ([`LeakError::NotKept`]).
pub fn leak_test(
    frames: &mut Frames,
    memory: &mut impl FrameMemory,
    count: u64,
) -> Result<Leak, LeakError> {
    let before = frames.counts();
    let mut chain = Chain::new();
    for position in 0..count {
        let mut frame = frames.allocate().ok_or(LeakError::OutOfFrames(position))?;
        let address = frame.address();
        let words = memory
            .frame(&mut frame)
            .ok_or(LeakError::NotLent(address))?;
        for (index, word) in (0u64..).zip(words.iter_mut()).skip(1) {
            *word = pattern(address, index);
        }
        chain.push(memory, frame).map_err(|(error, _)| error)?;
    }
    let during = frames.counts();
    let wanted = Counts {
        free: before.free.wrapping_sub(count),
        in_use: before.in_use.wrapping_add(count),
        ..before
    };
    if during != wanted {
        return Err(LeakError::During);
    }
    for _ in 0..count {
        let mut frame = chain.pop(memory)?.ok_or(LeakError::Chain(NONE))?;
        let address = frame.address();
        let words = memory
            .frame(&mut frame)
            .ok_or(LeakError::NotLent(address))?;
        let mut words = (0u64..).zip(words.iter()).skip(1);
        if !words.all(|(index, &word)| word == pattern(address, index)) {
            return Err(LeakError::Changed(address));
        }
        frames
            .free(frame)
            .map_err(|_| LeakError::NotFreed(address))?;
    }
    // The first frame's link must have ended the chain: a pop past it is
    // refused if it did not.
    if let Some(frame) = chain.pop(memory)? {
        return Err(LeakError::Chain(frame.address()));
    }
    let after = frames.counts();
    if after != before {
        return Err(LeakError::After);
    }
    let recount = frames.recount();
    if recount != after {
        return Err(LeakError::Recount);
    }
    Ok(Leak {
        frames: count,
        before,
        during,
        after,
        recount,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn regions(list: &[(u64, u64, u32)]) -> Vec<Region> {
        list.iter()
            .map(|&(start, pages, kind)| Region {
                start,
                pages,
                kind: Kind::from_number(kind),
            })
            .collect()
    }

    /// The regions of a boot under QEMU with 256 MiB, as an earlier kernel
    /// read them from the hand-off (43 regions; the boot stage counted
    /// 52629 usable pages). Today's kernel sees slightly different
    /// figures, since its own size changes the list.
    fn small() -> Vec<Region> {
        regions(&[
            (0x0, 160, 1),
            (0x100000, 1792, 1),
            (0x800000, 8, 7),
            (0x808000, 3, 1),
            (0x80b000, 1, 7),
            (0x80c000, 5, 1),
            (0x811000, 239, 7),
            (0x900000, 3712, 3),
            (0x1780000, 41964, 1),
            (0xbb6c000, 32, 3),
            (0xbb8c000, 8632, 1),
            (0xdd44000, 4, 4),
            (0xdd48000, 115, 2),
            (0xddbb000, 54, 4),
            (0xddf1000, 1, 1),
            (0xddf2000, 8, 4),
            (0xddfa000, 5, 2),
            (0xddff000, 33, 4),
            (0xde20000, 1942, 3),
            (0xe5b6000, 1, 1),
            (0xe5b7000, 2, 3),
            (0xe5b9000, 1, 1),
            (0xe5ba000, 2, 4),
            (0xe5bc000, 6, 3),
            (0xe5c2000, 1, 4),
            (0xe5c3000, 1150, 3),
            (0xea41000, 193, 5),
            (0xeb02000, 2539, 3),
            (0xf4ed000, 512, 5),
            (0xf6ed000, 128, 10),
            (0xf76d000, 18, 6),
            (0xf77f000, 128, 7),
            (0xf7ff000, 1537, 3),
            (0xfe00000, 70, 1),
            (0xfe46000, 106, 3),
            (0xfeb0000, 4, 10),
            (0xfeb4000, 2, 7),
            (0xfeb6000, 62, 3),
            (0xfef4000, 132, 5),
            (0xff78000, 136, 7),
            (0xe0000000, 65536, 10),
            (0xffc00000, 1024, 8),
            (0xfd00000000, 3145728, 10),
        ])
    }

    /// The same with 5 GiB, from the same earlier kernel (40 regions;
    /// 1297809 usable pages).
    fn large() -> Vec<Region> {
        regions(&[
            (0x0, 160, 1),
            (0x100000, 1792, 1),
            (0x800000, 8, 7),
            (0x808000, 3, 1),
            (0x80b000, 1, 7),
            (0x80c000, 5, 1),
            (0x811000, 239, 7),
            (0x900000, 3712, 3),
            (0x1780000, 500716, 1),
            (0x7bb6c000, 32, 3),
            (0x7bb8c000, 8684, 1),
            (0x7dd78000, 12, 4),
            (0x7dd84000, 124, 2),
            (0x7de00000, 33, 4),
            (0x7de21000, 1944, 3),
            (0x7e5b9000, 1, 1),
            (0x7e5ba000, 2, 4),
            (0x7e5bc000, 6, 3),
            (0x7e5c2000, 1, 4),
            (0x7e5c3000, 1150, 3),
            (0x7ea41000, 193, 5),
            (0x7eb02000, 2539, 3),
            (0x7f4ed000, 512, 5),
            (0x7f6ed000, 128, 10),
            (0x7f76d000, 18, 6),
            (0x7f77f000, 128, 7),
            (0x7f7ff000, 1537, 3),
            (0x7fe00000, 70, 1),
            (0x7fe46000, 106, 3),
            (0x7feb0000, 4, 10),
            (0x7feb4000, 2, 7),
            (0x7feb6000, 62, 3),
            (0x7fef4000, 132, 5),
            (0x7ff78000, 136, 7),
            (0xe0000000, 65536, 10),
            (0xffc00000, 1024, 8),
            (0x100000000, 262144, 1),
            (0x140000000, 54, 4),
            (0x140036000, 524234, 1),
            (0xfd00000000, 3145728, 10),
        ])
    }

    fn plan_of(list: &[Region]) -> Result<Plan, FramesError> {
        plan(|| list.iter().copied())
    }

    /// Builds the tracker `list` plans for, in a bitmap of its own.
    fn built(list: &[Region], bitmap: &mut Vec<u64>) -> Result<(Plan, Counts), FramesError> {
        let plan = plan_of(list)?;
        bitmap.resize((plan.block_words() - plan.region_words()) as usize, 0);
        let tracker = build(Setup::for_test(), &plan, list.iter().copied(), bitmap)?;
        Ok((plan, tracker.counts()))
    }

    #[test]
    fn the_256_mib_machine() {
        let list = small();
        let usable: u64 = list
            .iter()
            .filter(|r| r.kind == Kind::Usable)
            .map(|r| r.pages)
            .sum();
        assert_eq!(usable, 52629);
        let plan = plan_of(&list).unwrap();
        // From 1 MiB to the end of the usable region at 0xFE00000.
        let covered = (0xfe46000 - MIB) / 4096;
        assert_eq!(covered, 64838);
        // 43 regions of three words, then two words per 64 frames.
        let bytes = (43 * 3 + covered.div_ceil(64) * 2) * 8;
        assert_eq!(bytes, 17256);
        assert_eq!(
            plan,
            Plan {
                regions: 43,
                base: MIB,
                covered,
                held: 160,
                block: MIB,
                block_pages: 5,
                expected: Counts {
                    covered,
                    usable: 52629 - 160,
                    free: 52629 - 160 - 5,
                    in_use: 5,
                },
            }
        );
        let mut bitmap = Vec::new();
        assert_eq!(built(&list, &mut bitmap), Ok((plan, plan.expected)));
    }

    #[test]
    fn the_5_gib_machine() {
        let list = large();
        let plan = plan_of(&list).unwrap();
        // The last usable region ends at 7 GiB.
        let covered = (7 * GIB - MIB) / 4096;
        assert_eq!(covered, 1_834_752);
        assert_eq!(plan.regions, 40);
        assert_eq!(plan.held, 160);
        assert_eq!((plan.base, plan.block), (MIB, MIB));
        // (40 * 3 + 57336) words of 8 bytes: 459648 bytes, 113 pages.
        assert_eq!(plan.block_pages, 113);
        assert_eq!(
            plan.expected,
            Counts {
                covered,
                usable: 1_297_809 - 160,
                free: 1_297_809 - 160 - 113,
                in_use: 113,
            }
        );
        let mut bitmap = Vec::new();
        assert_eq!(built(&list, &mut bitmap), Ok((plan, plan.expected)));
    }

    #[test]
    fn only_usable_memory_at_or_above_1_mib_is_tracked() {
        // Every kind but usable, at 1 MiB and above, and usable memory
        // reaching across 1 MiB.
        let list = regions(&[
            (0, 0x200, 1),
            (0x200000, 0x10, 2),
            (0x210000, 0x10, 3),
            (0x220000, 0x10, 4),
            (0x230000, 0x10, 5),
            (0x240000, 0x10, 6),
            (0x250000, 0x10, 7),
            (0x260000, 0x10, 8),
            (0x270000, 0x10, 9),
            (0x280000, 0x10, 10),
            (0x290000, 0x10, 1),
        ]);
        let ranges: Vec<_> = tracked(list.iter().copied()).collect();
        assert_eq!(ranges, [(MIB, 0x100), (0x290000, 0x10)]);
        assert_eq!(held(list.iter().copied()), 0x100);
        let plan = plan_of(&list).unwrap();
        assert_eq!((plan.base, plan.covered), (MIB, (0x2A0000 - MIB) / 4096));
        assert_eq!(plan.expected.usable, 0x110);
        // A region starting at 0: frame 0 is never tracked.
        let list = regions(&[(0, 0x1000, 1)]);
        let plan = plan_of(&list).unwrap();
        assert_eq!(plan.base, MIB);
        assert_eq!(plan.held, 256);
        let mut bitmap = Vec::new();
        let plan = plan_of(&list).unwrap();
        bitmap.resize((plan.block_words() - plan.region_words()) as usize, 0);
        let mut tracker =
            build(Setup::for_test(), &plan, list.iter().copied(), &mut bitmap).unwrap();
        let mut lowest = u64::MAX;
        while let Some(frame) = tracker.allocate() {
            lowest = lowest.min(frame.address());
        }
        assert_eq!(lowest, MIB + 4096);
        assert_eq!(tracker.counts().in_use, 0x1000 - 256);
    }

    #[test]
    fn usable_memory_below_1_mib_only_is_nothing_to_track() {
        for list in [
            regions(&[(0, 160, 1), (0x100000, 0x100, 3)]),
            regions(&[(0x1000, 1, 1)]),
            regions(&[(0x100000, 0x100, 3)]),
            regions(&[]),
        ] {
            assert_eq!(plan_of(&list), Err(FramesError::NoUsable), "{list:?}");
        }
    }

    #[test]
    fn a_single_small_region() {
        // One page above 1 MiB: the block alone takes it, nothing is free.
        let list = regions(&[(MIB, 1, 1)]);
        let plan = plan_of(&list).unwrap();
        assert_eq!((plan.covered, plan.block_pages, plan.block), (1, 1, MIB));
        let mut bitmap = Vec::new();
        let (_, counts) = built(&list, &mut bitmap).unwrap();
        assert_eq!(
            counts,
            Counts {
                covered: 1,
                usable: 1,
                free: 0,
                in_use: 1
            }
        );
    }

    #[test]
    fn the_block_goes_in_the_first_range_that_holds_it() {
        // Ranges of 1, 4 and 8 pages, then a large one: a 5-page block goes
        // at the 8-page range, which keeps 3 free pages after it.
        let list = regions(&[
            (MIB, 1, 1),
            (2 * MIB, 4, 1),
            (3 * MIB, 8, 1),
            (8 * MIB, 0x1_0000, 1),
            (8 * MIB + 0x1000_0000, 0x100, 3),
        ]);
        let plan = plan_of(&list).unwrap();
        let covered = (8 * MIB + 0x1000_0000 - MIB) / 4096;
        assert_eq!(plan.covered, covered);
        assert_eq!(
            plan.block_pages,
            (5 * 3 + covered.div_ceil(64) * 2) * 8 / 4096 + 1
        );
        assert_eq!(plan.block_pages, 5);
        assert_eq!(plan.block, 3 * MIB);
        let mut bitmap = vec![0; (plan.block_words() - plan.region_words()) as usize];
        let mut tracker =
            build(Setup::for_test(), &plan, list.iter().copied(), &mut bitmap).unwrap();
        // The lowest free frames: the 1- and 4-page ranges, then the three
        // after the block, then the large range.
        let mut handed = Vec::new();
        for _ in 0..9 {
            handed.push(tracker.allocate().unwrap().address());
        }
        assert_eq!(
            handed,
            [
                MIB,
                2 * MIB,
                2 * MIB + 0x1000,
                2 * MIB + 0x2000,
                2 * MIB + 0x3000,
                3 * MIB + 0x5000,
                3 * MIB + 0x6000,
                3 * MIB + 0x7000,
                8 * MIB
            ]
        );
    }

    #[test]
    fn regions_too_small_for_the_block_are_refused() {
        // QEMU's 256 MiB machine with every usable region cut to 4 pages,
        // as the `frames-no-room` kernel cuts them: the block needs 5.
        let list: Vec<_> = small().into_iter().map(|r| cut(r, 4)).collect();
        assert_eq!(plan_of(&list), Err(FramesError::NoRoom(5)));
        // Touching usable regions are not joined to hold the block: two of
        // 10 pages, and one page 960 MiB on, which makes the block 16 pages
        // (3 regions and 245761 frames: 9 + 7682 words).
        let list = regions(&[
            (MIB, 10, 1),
            (MIB + 0xA000, 10, 1),
            (MIB + 0x3C00_0000, 1, 1),
        ]);
        assert_eq!(plan_of(&list), Err(FramesError::NoRoom(16)));
        // With one page more in the second, it holds the block.
        let list = regions(&[
            (MIB, 10, 1),
            (MIB + 0xA000, 16, 1),
            (MIB + 0x3C00_0000, 1, 1),
        ]);
        assert_eq!(plan_of(&list).map(|plan| plan.block), Ok(MIB + 0xA000));
        // Too small even for a block of one page.
        let list = regions(&[(MIB, 1, 3)]);
        assert_eq!(plan_of(&list), Err(FramesError::NoUsable));
        // Cutting leaves every other kind as it is.
        let reserved = Region {
            start: 0,
            pages: 100,
            kind: Kind::Reserved,
        };
        assert_eq!(cut(reserved, 4), reserved);
    }

    #[test]
    fn touching_regions_go_to_the_tracker_one_by_one() {
        let list = regions(&[
            (MIB, 0x10, 1),
            (MIB + 0x10_000, 0x10, 1),
            (MIB + 0x20_000, 0x10, 3),
            (MIB + 0x30_000, 0x10, 1),
        ]);
        let mut bitmap = Vec::new();
        let (plan, counts) = built(&list, &mut bitmap).unwrap();
        assert_eq!(plan.block_pages, 1);
        assert_eq!(counts.usable, 0x30);
        assert_eq!(counts.covered, 0x40);
        assert_eq!(counts.in_use, 1);
    }

    #[test]
    fn usable_memory_above_4_gib_only() {
        let list = regions(&[(0, 0x100, 3), (0x100000, 0x7FF00, 3), (4 * GIB, 0x40000, 1)]);
        let mut bitmap = Vec::new();
        let (plan, counts) = built(&list, &mut bitmap).unwrap();
        assert_eq!((plan.base, plan.block, plan.held), (4 * GIB, 4 * GIB, 0));
        assert_eq!(counts.covered, 0x40000);
        assert_eq!(counts.usable, 0x40000);
    }

    #[test]
    fn the_largest_sizes_do_not_overflow() {
        // Usable memory from 1 MiB to the hand-off's limit, 2^52.
        let pages = ((1 << 52) - MIB) / 4096;
        let list = regions(&[(MIB, pages, 1)]);
        let plan = plan_of(&list).unwrap();
        assert_eq!(plan.covered, pages);
        assert_eq!(
            plan.block_pages,
            (3 + pages.div_ceil(64) * 2) * 8 / 4096 + 1
        );
        assert_eq!(plan.expected.free, pages - plan.block_pages);
        // Two regions at the ends of the address range, too far apart for
        // the small one to hold the block.
        let list = regions(&[(MIB, 1, 1), ((1 << 52) - 4096, 1, 1)]);
        assert!(matches!(plan_of(&list), Err(FramesError::NoRoom(_))));
    }

    #[test]
    fn more_regions_than_the_bound_are_refused() {
        // A large region, then one-page regions with gaps between them.
        let list: Vec<_> = (0..300u64)
            .map(|i| Region {
                start: MIB + i * 0x10_0000,
                pages: if i == 0 { 100 } else { 1 },
                kind: Kind::Usable,
            })
            .collect();
        assert_eq!(plan_of(&list), Err(FramesError::TooManyRegions(300)));
        assert_eq!(plan_of(&list[..257]), Err(FramesError::TooManyRegions(257)));
        assert!(plan_of(&list[..256]).is_ok());
        // The copy refuses more than its words hold.
        let mut words = [0u64; 7];
        assert_eq!(
            Copied::store(list[..3].iter().copied(), &mut words).map(|_| ()),
            Err(FramesError::TooManyRegions(3))
        );
    }

    #[test]
    fn regions_out_of_order_or_overlapping_are_refused() {
        let list = regions(&[(2 * MIB, 1, 1), (MIB, 1, 1)]);
        assert_eq!(plan_of(&list), Err(FramesError::Unsorted(MIB)));
        let list = regions(&[(MIB, 2, 1), (MIB + 0x1000, 1, 3)]);
        assert_eq!(plan_of(&list), Err(FramesError::Unsorted(MIB + 0x1000)));
    }

    #[test]
    fn the_copy_reads_back_as_the_regions() {
        let list = small();
        let mut words = vec![0u64; list.len() * 3 + 5];
        let copied = Copied::store(list.iter().copied(), &mut words).unwrap();
        assert_eq!(copied.regions().collect::<Vec<_>>(), list);
        assert_eq!(plan(|| copied.regions()), plan_of(&list));
    }

    #[test]
    fn a_tracker_that_breaks_the_plan_is_refused() {
        let list = small();
        let plan = plan_of(&list).unwrap();
        let mut bitmap = vec![0u64; (plan.block_words() - plan.region_words()) as usize];
        // Fed the block's range twice: the tracker refuses the overlap.
        let twice = list.iter().copied().chain([Region {
            start: plan.block,
            pages: 1,
            kind: Kind::Usable,
        }]);
        assert_eq!(
            build(Setup::for_test(), &plan, twice, &mut bitmap).map(|_| ()),
            Err(FramesError::Refused(TrackerError::Overlap, plan.block))
        );
        // A bitmap too small.
        let mut short = vec![0u64; 10];
        assert_eq!(
            build(Setup::for_test(), &plan, list.iter().copied(), &mut short).map(|_| ()),
            Err(FramesError::Refused(
                TrackerError::BitmapTooSmall,
                plan.base
            ))
        );
        // A region missing: the counts are not the plan's.
        let fewer = list.iter().copied().filter(|r| r.start != 0xfe00000);
        assert_eq!(
            build(Setup::for_test(), &plan, fewer, &mut bitmap).map(|_| ()),
            Err(FramesError::Counts)
        );
        // A block outside what the tracker covers.
        let mut outside = plan;
        outside.block = plan.base + plan.covered * 4096;
        assert_eq!(
            build(
                Setup::for_test(),
                &outside,
                list.iter().copied(),
                &mut bitmap
            )
            .map(|_| ()),
            Err(FramesError::Refused(
                TrackerError::OutOfRange,
                outside.block
            ))
        );
    }

    /// Frames as a map from address to words, as the leak test sees them.
    #[derive(Default)]
    struct Lent {
        words: BTreeMap<u64, [u64; FRAME_WORDS]>,
        /// Addresses that share the frame of another.
        alias: BTreeMap<u64, u64>,
        /// An address that may not be lent.
        refuse: Option<u64>,
        /// A word index whose writes are lost.
        lose: Option<usize>,
        /// A frame whose link is changed to another address when lent.
        relink: Option<(u64, u64)>,
        /// Every address asked for, in order.
        asked: Vec<u64>,
    }

    impl FrameMemory for Lent {
        fn frame<'f>(&'f mut self, frame: &'f mut Frame) -> Option<&'f mut [u64; FRAME_WORDS]> {
            let address = frame.address();
            self.asked.push(address);
            if self.refuse == Some(address) {
                return None;
            }
            let address = self.alias.get(&address).copied().unwrap_or(address);
            let frame = self.words.entry(address).or_insert([0; FRAME_WORDS]);
            if let Some(index) = self.lose {
                frame[index] = 0;
            }
            if let Some((_, link)) = self.relink.filter(|&(at, _)| at == address) {
                frame[0] = link;
            }
            Some(frame)
        }
    }

    /// The tracker for the 256 MiB machine, in `bitmap`.
    fn small_tracker(bitmap: &mut Vec<u64>) -> Frames<'_> {
        let list = small();
        let plan = plan_of(&list).unwrap();
        bitmap.resize((plan.block_words() - plan.region_words()) as usize, 0);
        build(Setup::for_test(), &plan, list.iter().copied(), bitmap).unwrap()
    }

    #[test]
    fn the_leak_test_returns_every_count_to_where_it_was() {
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let before = tracker.counts();
        let mut frames = Lent::default();
        let leak = leak_test(&mut tracker, &mut frames, LEAK_FRAMES).unwrap();
        assert_eq!(leak.frames, 2048);
        assert_eq!(leak.before, before);
        assert_eq!(leak.after, before);
        assert_eq!(leak.recount, before);
        assert_eq!(leak.during.free, before.free - 2048);
        assert_eq!(leak.during.in_use, 5 + 2048);
        // It crossed the gaps: frames of the first three ranges and the
        // fourth, each written whole.
        assert_eq!(frames.words.len(), 2048);
        assert!(frames.words.contains_key(&0x808000));
        assert!(frames.words.contains_key(&0x80c000));
        assert!(frames.words.contains_key(&0x1780000));
        assert!(!frames.words.keys().any(|&a| a < MIB + 5 * 4096));
        let frame = frames.words[&0x1780000];
        assert_eq!(frame[7], pattern(0x1780000, 7));
        assert_eq!(frame[0], 0x80c000 + 4 * 4096);
        // And again, the same.
        assert_eq!(leak_test(&mut tracker, &mut frames, LEAK_FRAMES), Ok(leak));
    }

    #[test]
    fn the_leak_test_finds_a_frame_handed_out_twice() {
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        // Two addresses lead to the same memory: the earlier one's words
        // read back as the later one's.
        let mut frames = Lent::default();
        frames.alias.insert(0x110000, 0x120000);
        assert_eq!(
            leak_test(&mut tracker, &mut frames, LEAK_FRAMES),
            Err(LeakError::Changed(0x110000))
        );
    }

    #[test]
    fn the_leak_test_finds_lost_writes_and_refused_frames() {
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let mut frames = Lent {
            lose: Some(300),
            ..Lent::default()
        };
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 3),
            Err(LeakError::Changed(MIB + 7 * 4096))
        );
        // The first word after the link is checked too.
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let mut frames = Lent {
            lose: Some(1),
            ..Lent::default()
        };
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 3),
            Err(LeakError::Changed(MIB + 7 * 4096))
        );
        // A lost link is no frame the chain holds, and is not followed.
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let mut frames = Lent {
            lose: Some(0),
            ..Lent::default()
        };
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 3),
            Err(LeakError::Chain(0))
        );
        assert!(!frames.asked.contains(&0));
        // A first frame whose link leads on: the chain does not end there.
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let mut frames = Lent {
            relink: Some((MIB + 5 * 4096, 0x900000)),
            ..Lent::default()
        };
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 3),
            Err(LeakError::Chain(0x900000))
        );
        let mut bitmap = Vec::new();
        let mut tracker = small_tracker(&mut bitmap);
        let mut frames = Lent {
            refuse: Some(MIB + 6 * 4096),
            ..Lent::default()
        };
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 3),
            Err(LeakError::NotLent(MIB + 6 * 4096))
        );
    }

    #[test]
    fn the_leak_test_stops_when_frames_run_out() {
        let list = regions(&[(MIB, 4, 1)]);
        let plan = plan_of(&list).unwrap();
        let mut bitmap = vec![0u64; 2];
        let mut tracker =
            build(Setup::for_test(), &plan, list.iter().copied(), &mut bitmap).unwrap();
        let mut frames = Lent::default();
        assert_eq!(
            leak_test(&mut tracker, &mut frames, 4),
            Err(LeakError::OutOfFrames(3))
        );
        // Exactly the free frames is fine.
        let mut bitmap = vec![0u64; 2];
        let mut tracker =
            build(Setup::for_test(), &plan, list.iter().copied(), &mut bitmap).unwrap();
        assert!(leak_test(&mut tracker, &mut frames, 3).is_ok());
    }

    #[test]
    fn the_setup_is_given_once() {
        let once = Once::new();
        assert!(once.take().is_some());
        assert!(once.take().is_none());
        assert!(once.take().is_none());
        // The kernel's own flag: no other test takes it.
        assert!(setup().is_some());
        assert!(setup().is_none());
        assert_eq!(
            reason(FramesError::Again).0,
            "the frame tracker is set up already"
        );
    }

    #[test]
    fn a_frame_is_handed_out_with_its_token_and_freed_by_it() {
        let mut bitmap = Vec::new();
        let mut frames = small_tracker(&mut bitmap);
        let before = frames.counts();
        let first = frames.allocate().unwrap();
        let second = frames.allocate().unwrap();
        // The lowest free frames, after the block's five.
        assert_eq!(first.address(), MIB + 5 * 4096);
        assert_eq!(second.address(), MIB + 6 * 4096);
        assert_eq!(frames.counts().in_use, before.in_use + 2);
        frames.free(first).unwrap();
        assert_eq!(frames.counts().in_use, before.in_use + 1);
        // The freed frame is the next handed out, with a new token.
        let again = frames.allocate().unwrap();
        assert_eq!(again.address(), MIB + 5 * 4096);
        frames.free(again).unwrap();
        frames.free(second).unwrap();
        assert_eq!(frames.counts(), before);
        assert_eq!(frames.recount(), before);
        // A token from another tracker is refused by the library, and the
        // refusal is passed on.
        let mut other_bitmap = Vec::new();
        let mut other = small_tracker(&mut other_bitmap);
        let stray = other.allocate().unwrap();
        assert_eq!(frames.free(stray), Err(TrackerError::NotInUse));
        assert_eq!(frames.counts(), before);
        // With nothing free, no token.
        let list = regions(&[(MIB, 2, 1)]);
        let plan = plan_of(&list).unwrap();
        let mut bitmap = vec![0u64; 2];
        let mut full = build(Setup::for_test(), &plan, list.iter().copied(), &mut bitmap).unwrap();
        assert_eq!(full.counts().free, 1);
        assert!(full.allocate().is_some());
        assert_eq!(full.allocate(), None);
    }

    #[test]
    fn table_frames_keep_their_tokens_in_runs() {
        let mut bitmap = Vec::new();
        let mut frames = small_tracker(&mut bitmap);
        let mut tables = TableFrames::new();
        // Neighbouring frames are one run.
        for page in 5..9 {
            let frame = frames.allocate().unwrap();
            assert_eq!(tables.keep(frame), Ok(MIB + page * 4096));
        }
        assert_eq!(tables.runs(), 1);
        assert!(tables.holds(MIB + 5 * 4096) && tables.holds(MIB + 8 * 4096));
        assert!(!tables.holds(MIB + 4 * 4096) && !tables.holds(MIB + 9 * 4096));
        // The block's frames are not tables.
        assert!(!tables.holds(MIB));
        // Frames apart from each other take a run each, until the record
        // is full: then the token comes back, to be freed.
        let mut held = Vec::new();
        for _ in 1..TABLE_RUNS {
            held.push(frames.allocate().unwrap());
            let frame = frames.allocate().unwrap();
            let address = frame.address();
            assert_eq!(tables.keep(frame), Ok(address));
        }
        assert_eq!(tables.runs(), TABLE_RUNS);
        // 16 runs, as `docs/kernel.md` says.
        assert_eq!(tables.runs(), 16);
        held.push(frames.allocate().unwrap());
        let frame = frames.allocate().unwrap();
        let address = frame.address();
        let back = tables.keep(frame).unwrap_err();
        assert_eq!(back.address(), address);
        assert!(!tables.holds(address));
        frames.free(back).unwrap();
        // One that joins a run still fits.
        let gap = held.pop().unwrap();
        assert_eq!(tables.keep(gap), Ok(address - 4096));
        assert_eq!(tables.runs(), TABLE_RUNS);
    }

    #[test]
    fn the_chain_gives_back_its_tokens_last_first() {
        let mut bitmap = Vec::new();
        let mut frames = small_tracker(&mut bitmap);
        let mut lent = Lent::default();
        let mut chain = Chain::new();
        assert_eq!(chain.pop(&mut lent), Ok(None));
        for _ in 0..3 {
            let frame = frames.allocate().unwrap();
            chain.push(&mut lent, frame).unwrap();
        }
        assert_eq!(chain.held(), 3);
        // Each frame's word 0 names the one pushed before it.
        assert_eq!(lent.words[&(MIB + 5 * 4096)][0], NONE);
        assert_eq!(lent.words[&(MIB + 6 * 4096)][0], MIB + 5 * 4096);
        assert_eq!(lent.words[&(MIB + 7 * 4096)][0], MIB + 6 * 4096);
        for page in [7, 6, 5] {
            let frame = chain.pop(&mut lent).unwrap().unwrap();
            assert_eq!(frame.address(), MIB + page * 4096);
            frames.free(frame).unwrap();
        }
        assert_eq!(chain.held(), 0);
        assert_eq!(chain.pop(&mut lent), Ok(None));
        // Once emptying, it takes no frame, even one above all it took.
        let frame = frames.allocate().unwrap();
        let mut more: Vec<_> = (0..3).map(|_| frames.allocate().unwrap()).collect();
        let (error, above) = chain.push(&mut lent, more.pop().unwrap()).unwrap_err();
        assert_eq!(error, LeakError::NotKept(MIB + 8 * 4096));
        more.push(above);
        for frame in more {
            frames.free(frame).unwrap();
        }
        // A frame that may not be lent comes back from `push`.
        let mut chain = Chain::new();
        lent.refuse = Some(frame.address());
        let (error, back) = chain.push(&mut lent, frame).unwrap_err();
        assert_eq!(error, LeakError::NotLent(MIB + 5 * 4096));
        assert_eq!(chain.held(), 0);
        lent.refuse = None;
        // A link that is no frame's address, or that ends the chain too
        // soon, is refused: the frame it was read from comes back, and
        // every pop after is refused.
        chain.push(&mut lent, back).unwrap();
        chain.push(&mut lent, frames.allocate().unwrap()).unwrap();
        let top = MIB + 6 * 4096;
        lent.relink = Some((top, MIB + 5 * 4096 + 8));
        assert_eq!(chain.pop(&mut lent).unwrap().unwrap().address(), top);
        for _ in 0..2 {
            assert_eq!(
                chain.pop(&mut lent),
                Err(LeakError::Chain(MIB + 5 * 4096 + 8))
            );
        }
        let mut chain = Chain::new();
        chain.push(&mut lent, frames.allocate().unwrap()).unwrap();
        chain.push(&mut lent, frames.allocate().unwrap()).unwrap();
        lent.relink = Some((MIB + 8 * 4096, NONE));
        assert!(chain.pop(&mut lent).unwrap().is_some());
        assert_eq!(chain.pop(&mut lent), Err(LeakError::Chain(NONE)));
        lent.relink = None;
        // A frame below one taken before is refused, and nothing changes.
        let mut chain = Chain::new();
        let low = frames.allocate().unwrap();
        let high = frames.allocate().unwrap();
        let (low_address, high_address) = (low.address(), high.address());
        chain.push(&mut lent, high).unwrap();
        let (error, _) = chain.push(&mut lent, low).unwrap_err();
        assert_eq!(error, LeakError::NotKept(low_address));
        assert_eq!(chain.held(), 1);
        assert_eq!(
            chain.pop(&mut lent).unwrap().unwrap().address(),
            high_address
        );
        // Frames apart from each other take a run each, until the record
        // is full.
        let mut chain = Chain::new();
        for _ in 0..CHAIN_RUNS {
            frames.allocate().unwrap();
            chain.push(&mut lent, frames.allocate().unwrap()).unwrap();
        }
        // One that joins the last run still fits; one apart does not.
        chain.push(&mut lent, frames.allocate().unwrap()).unwrap();
        frames.allocate().unwrap();
        let apart = frames.allocate().unwrap();
        let address = apart.address();
        let (error, _) = chain.push(&mut lent, apart).unwrap_err();
        assert_eq!(error, LeakError::NotKept(address));
        assert_eq!(chain.held(), CHAIN_RUNS as u64 + 1);
        // 16 runs, as `docs/kernel.md` says.
        assert_eq!(CHAIN_RUNS, 16);
    }

    #[test]
    fn a_link_that_does_not_read_back_makes_no_token() {
        // A table frame first, its token kept, then the leak test's three
        // frames after it: `first`, `second`, `top`.
        let first = MIB + 6 * 4096;
        let second = first + 4096;
        let top = second + 4096;
        let table = MIB + 5 * 4096;
        let outside = {
            let plan = plan_of(&small()).unwrap();
            plan.base + plan.covered * 4096
        };
        // The frame whose word 0 is changed, the address it is changed to,
        // and the error the test ends in.
        let cases = [
            // The tracker's block.
            (top, MIB, LeakError::Chain(MIB)),
            // A table frame the record holds.
            (top, table, LeakError::Chain(table)),
            // Frame 0.
            (top, 0, LeakError::Chain(0)),
            // A frame that is free.
            (top, MIB + 100 * 4096, LeakError::Chain(MIB + 100 * 4096)),
            // A frame outside what the tracker covers.
            (top, outside, LeakError::Chain(outside)),
            // The frame itself, and one popped already: cycles.
            (top, top, LeakError::Chain(top)),
            (second, top, LeakError::Chain(top)),
            // A frame of the chain further down: `second` is skipped, so
            // the chain ends with a frame left.
            (top, first, LeakError::Chain(NONE)),
        ];
        for (at, link, error) in cases {
            let mut bitmap = Vec::new();
            let mut frames = small_tracker(&mut bitmap);
            let mut tables = TableFrames::new();
            assert_eq!(tables.keep(frames.allocate().unwrap()), Ok(table));
            let before = frames.counts();
            let mut lent = Lent {
                relink: Some((at, link)),
                ..Lent::default()
            };
            assert_eq!(
                leak_test(&mut frames, &mut lent, 3),
                Err(error),
                "{link:#x}"
            );
            // Nothing outside the chain's own frames was asked for.
            assert!(
                lent.asked.iter().all(|a| [first, second, top].contains(a)),
                "{link:#x}: {:x?}",
                lent.asked
            );
            // The frames not given back stay in use: a leak, reported.
            assert!(frames.counts().in_use > before.in_use, "{link:#x}");
        }
    }

    #[test]
    fn tracker_refusals_keep_the_reason_and_address() {
        let cases = [
            (
                TrackerError::Unaligned,
                "the tracker requires a 4 KiB aligned address at",
            ),
            (
                TrackerError::Empty,
                "the tracker refused a range with zero pages at",
            ),
            (
                TrackerError::Overflow,
                "the tracker refused an overflowing range at",
            ),
            (
                TrackerError::BitmapTooSmall,
                "the tracker's bitmap is too small at",
            ),
            (
                TrackerError::OutOfRange,
                "the address or range is outside the tracker at",
            ),
            (
                TrackerError::Overlap,
                "the range overlaps usable frames in the tracker at",
            ),
            (
                TrackerError::InUse,
                "the range contains a frame in use in the tracker at",
            ),
            (
                TrackerError::NotInUse,
                "the frame is not in use in the tracker at",
            ),
        ];
        for (error, text) in cases {
            for address in [0x1234_5000, 0x9876_5000] {
                assert_eq!(
                    reason(FramesError::Refused(error, address)),
                    (text, Some(Value::Address(address))),
                    "{error:?} at {address:#x}",
                );
            }
        }
        let mut texts: Vec<_> = cases
            .map(|(error, _)| reason(FramesError::Refused(error, 1)).0)
            .to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), cases.len());
    }
    #[test]
    fn every_reason_reads_differently() {
        let errors = [
            FramesError::TooManyRegions(0),
            FramesError::Unsorted(0),
            FramesError::NoUsable,
            FramesError::NoRoom(0),
            FramesError::NotLent(0),
            FramesError::Refused(TrackerError::Overlap, 0),
            FramesError::NotInPlace(0),
            FramesError::Counts,
            FramesError::Recount,
            FramesError::Again,
        ];
        let mut texts: Vec<_> = errors.map(|error| reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), errors.len());
        let errors = [
            LeakError::OutOfFrames(0),
            LeakError::NotLent(0),
            LeakError::Changed(0),
            LeakError::NotFreed(0),
            LeakError::Chain(0),
            LeakError::NotKept(0),
            LeakError::During,
            LeakError::After,
            LeakError::Recount,
        ];
        let mut texts: Vec<_> = errors.map(|error| leak_reason(error).0).to_vec();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), errors.len());
    }

    /// A plan whose block is not at the start of what is covered, so that
    /// every edge of both ranges is its own frame: 100 frames covered from
    /// 1 MiB, the block 5 of them from the eleventh.
    fn edges() -> Plan {
        Plan {
            regions: 1,
            base: MIB,
            covered: 100,
            held: 0,
            block: MIB + 10 * 4096,
            block_pages: 5,
            expected: Counts {
                covered: 100,
                usable: 100,
                free: 95,
                in_use: 5,
            },
        }
    }

    #[test]
    fn the_leak_test_lends_only_covered_frames_outside_the_block() {
        let plan = edges();
        let last_covered = MIB + 99 * 4096;
        let last_of_block = MIB + 14 * 4096;
        for (address, lent) in [
            // The edges of what is covered: the frame before, the first,
            // the last, the one after.
            (MIB - 4096, false),
            (MIB, true),
            (last_covered, true),
            (last_covered + 4096, false),
            // The edges of the block: the frame before, its first, its
            // last, the one after.
            (plan.block - 4096, true),
            (plan.block, false),
            (last_of_block, false),
            (last_of_block + 4096, true),
            // Far outside: frame 0, and the top of the address range.
            (0, false),
            (!0xFFF, false),
        ] {
            assert_eq!(lendable(&plan, address), lent, "{address:#x}");
        }
    }

    #[test]
    fn a_plan_that_reaches_the_top_of_the_address_range_does_not_overflow() {
        // No boot makes such a plan, but the check must answer, not
        // overflow: what is covered, and the block, end at 2^64.
        const TOP: u64 = 1 << 52;
        let plan = Plan {
            base: 0u64.wrapping_sub(TOP),
            covered: TOP / 4096,
            block: 0u64.wrapping_sub(16 * 4096),
            block_pages: 16,
            ..edges()
        };
        for (address, lent) in [
            (plan.base - 4096, false),
            (plan.base, true),
            (plan.block - 4096, true),
            (plan.block, false),
            (!0xFFF, false),
            (u64::MAX, false),
            (0, false),
        ] {
            assert_eq!(lendable(&plan, address), lent, "{address:#x}");
        }
        // And past the top: every frame from the base on is covered.
        let past = Plan {
            covered: u64::MAX,
            block: 0,
            block_pages: u64::MAX,
            ..plan
        };
        assert!(!lendable(&past, plan.base - 4096));
        assert!(!lendable(&past, plan.base));
        let outside = Plan {
            block: 0,
            block_pages: 1,
            ..past
        };
        assert!(lendable(&outside, plan.base));
        assert!(lendable(&outside, u64::MAX));
        assert!(!lendable(&outside, 0));
    }

    #[test]
    fn on_qemus_machines_the_first_covered_frame_is_the_blocks() {
        for list in [small(), large()] {
            let plan = plan_of(&list).unwrap();
            assert_eq!(plan.block, plan.base);
            assert!(!lendable(&plan, plan.base));
            assert!(lendable(&plan, plan.base + plan.block_pages * 4096));
            assert!(lendable(&plan, plan.base + (plan.covered - 1) * 4096));
            assert!(!lendable(&plan, plan.base + plan.covered * 4096));
        }
    }

    #[test]
    fn the_block_is_counted_in_words_for_the_lender() {
        // What `track_frames` lends and splits: the block's 5 pages, 512
        // words each, the copy of the 43 regions first, 3 words each.
        let plan = plan_of(&small()).unwrap();
        assert_eq!(plan.block_words(), 5 * 512);
        assert_eq!(plan.region_words(), 43 * 3);
    }

    #[test]
    fn the_record_of_table_frames_is_lent_once_and_empty() {
        let tables = table_frames().expect("the first request");
        assert_eq!(*tables, TableFrames::new());
        assert_eq!(tables.runs(), 0);
        assert!(table_frames().is_none());
    }
}
