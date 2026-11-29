//! The one place a line the kernel prints reaches the screen: the serial
//! writer (`serial::Com1::write_str`), which every line goes through, the
//! fault report and the panic handler's among them, hands each piece of
//! text here after it has sent it to the serial port. Until the screen is
//! ready the text is kept in a small buffer (`screen::Early`); [`start`]
//! maps the frame buffer, clears it, draws what was kept and from then on
//! draws everything on a console. Without a screen it does nothing more.
//!
//! The console lives in one static behind a flag that is taken, never
//! waited for: text that arrives while the flag is held (a fault or panic
//! inside the console code itself, or, should one ever print, an interrupt
//! handler that interrupted it) is not drawn, and the console is never
//! entered twice. The serial port has it already. A fault inside the
//! console code leaves the flag held for good, so the screen stays as it
//! was and everything after goes to the serial port only.

use core::cell::UnsafeCell;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};

use bismuth_display::{Console, Surface};

use crate::physical::{OwnTables, Physical};
use crate::screen::{self, Early, Report, ScreenError};
use crate::space::{self, DeviceArea, DeviceError};
use crate::{Memory, cpu, device, serial};

/// Where text goes besides the serial port. There is one, in a static, so
/// its size is its largest variant's whatever it holds: 2 KiB of the
/// kernel's writable data.
#[allow(clippy::large_enum_variant)]
enum State {
    /// Kept until the screen is ready.
    Early(Early),
    /// Drawn on the screen.
    Shown(Console<'static>),
    /// Nowhere: there is no screen, or it could not be used.
    Off,
}

/// The state, behind the flag that makes using it exclusive.
struct Shared {
    taken: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `state` is only reached through `with`, which first takes
// `taken` with an atomic swap and gives up if it was already taken, so at
// most one `&mut State` exists at any time, whatever runs, an interrupt
// or exception handler on this processor included. The kernel runs on one
// processor; on more, the swap and the release store still order the
// accesses.
unsafe impl Sync for Shared {}

static SHARED: Shared = Shared {
    taken: AtomicBool::new(false),
    state: UnsafeCell::new(State::Early(Early::new())),
};

/// Runs `work` on the state if the flag can be taken at once; otherwise
/// does nothing.
fn with(work: impl FnOnce(&mut State)) {
    if SHARED.taken.swap(true, Ordering::Acquire) {
        return;
    }
    // SAFETY: the swap took the flag, so nothing else holds a reference to
    // the state until it is given back below (see the `Sync` impl).
    work(unsafe { &mut *SHARED.state.get() });
    SHARED.taken.store(false, Ordering::Release);
}

/// Draws `text` on the screen, or keeps it until the screen is ready. The
/// serial writer calls this after sending the same text.
pub fn text(text: &str) {
    with(|state| match state {
        State::Early(early) => early.push(text),
        // The console's `write_str` never fails.
        State::Shown(console) => {
            let _ = console.write_str(text);
        }
        State::Off => {}
    });
}

/// Stops keeping text: there will be no screen.
fn off() {
    with(|state| *state = State::Off);
}

/// Puts `console` in use: clears the screen, draws what was kept, and from
/// then on draws everything. Returns the bytes drawn and the bytes that
/// did not fit the buffer.
fn show(mut console: Console<'static>) -> (u64, u64) {
    let mut counts = (0, 0);
    with(|state| {
        console.clear();
        if let State::Early(early) = state {
            let _ = console.write_str(early.text());
            counts = early.counts();
        }
        *state = State::Shown(console);
    });
    counts
}

/// Why the screen is not used: a refusal of the mode, or of the mapping.
enum Refused {
    Screen(ScreenError),
    Device(DeviceError),
}

/// The screen, once the leak test is done: if the hand-off gives a
/// display, checks its mode with the `display` library, maps its frame
/// buffer into the device area of the kernel's table `root`, uncached,
/// checks the mapping, lends it to a console, clears it, draws what was
/// printed so far and prints `BISMUTH KERNEL SCREEN ...`, which is the
/// first line drawn as it is printed. Without a display it prints the
/// `none` line; on any refusal its error line; either way the kernel goes
/// on with the serial port only.
pub fn start(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    read: &bismuth_handoff::Handoff,
    serial: &serial::Com1,
) {
    let mut out = |text: &str| serial.write_str(text);
    let Some(display) = read.display() else {
        off();
        screen::none_line(&mut out);
        return;
    };
    match map(memory, root, area, physical, &display) {
        Ok((console, mut report)) => {
            (report.replayed, report.lost) = show(console);
            screen::line(&report, &mut out);
        }
        Err(refused) => {
            off();
            match refused {
                Refused::Screen(error) => screen::error_line(error, &mut out),
                Refused::Device(error) => {
                    let (text, value) = space::device_reason(error);
                    out(screen::ERROR);
                    out(text);
                    match value {
                        Some(space::Value::Count(count)) => {
                            out(" ");
                            screen::decimal(&mut out, count);
                        }
                        Some(space::Value::Address(at)) => {
                            out(" ");
                            screen::hex(&mut out, at);
                        }
                        None => {}
                    }
                    out("\n");
                }
            }
        }
    }
}

/// The work of [`start`] up to the console: the mode checked, the page
/// attribute table's entry 3 uncached, the frame buffer mapped and each of
/// its last-level tables' first page and its last page looked up, the
/// table frames taken held to what the mapping's place in the device area
/// calls for, the bytes lent and the console made.
fn map(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    display: &bismuth_handoff::Display,
) -> Result<(Console<'static>, Report), Refused> {
    let checked = screen::check(display).map_err(Refused::Screen)?;
    space::check_pat(cpu::pat()).map_err(Refused::Device)?;
    let block = crate::block(memory);
    // SAFETY: the regions are the kernel's copy and the map was proved;
    // `block` is the tracker's. Used only by `device::map` to map into
    // `root`, the kernel's own top-level table, under the device area's
    // entry.
    let mut tables = unsafe {
        OwnTables::new(
            physical,
            &mut memory.tracker,
            memory.regions.regions(),
            block,
        )
    };
    let length = checked.layout.size() as u64;
    let registers = device::map(
        &mut tables,
        root,
        area,
        memory.regions.regions(),
        physical.reach(),
        display.frame_buffer,
        length,
    )
    .map_err(Refused::Device)?;
    let taken = tables.taken;
    let planned = *registers.planned();
    let expected = screen::table_frames(space::DEVICE_BASE, planned.virtual_start, planned.length);
    if taken != expected {
        return Err(Refused::Screen(ScreenError::Frames { taken, expected }));
    }
    // SAFETY: only for `translate_caching` from `root`, the top-level table
    // in CR3, whose tables are the kernel's and the boot stage's, in
    // memory the map covers.
    let mut reader = unsafe { crate::physical::Tables::new(physical) };
    let last = planned.length - bismuth_handoff::PAGE_SIZE;
    let tables_spanned = (0..planned.length).step_by(bismuth_paging::LARGE_PAGE_SIZE as usize);
    for offset in tables_spanned.chain([last]) {
        // The first page of each 2 MiB of the area the mapping reaches.
        let offset = offset.min(last);
        let found =
            bismuth_paging::translate_caching(&mut reader, root, planned.virtual_start + offset);
        if reader.outside.is_some() {
            return Err(Refused::Device(DeviceError::NotAsMapped(
                planned.virtual_start + offset,
            )));
        }
        space::check_mapped(&planned, offset, found).map_err(Refused::Device)?;
    }
    let address = registers.address();
    // SAFETY: the frame buffer is memory, not registers: the firmware's
    // Graphics Output Protocol gives it for drawing into with ordinary
    // reads and writes (UEFI 2.10, section 12.9), and a read changes
    // nothing. Its boot services have ended, so nothing of the firmware's
    // draws there any more, and nothing else in the kernel maps it: the
    // map of physical memory leaves it out (`device::map` refused it
    // otherwise) and this is the kernel's only mapping of it.
    let bytes = unsafe { device::lend_bytes(registers) }
        .ok_or(Refused::Device(DeviceError::NotAsMapped(address)))?;
    let surface = Surface::new(bytes, checked.layout)
        .map_err(|error| Refused::Screen(ScreenError::Mode(error)))?;
    let console = Console::new(
        surface,
        checked.scale,
        screen::FOREGROUND,
        screen::BACKGROUND,
    )
    .map_err(|error| Refused::Screen(ScreenError::Mode(error)))?;
    let report = Report {
        checked,
        physical: display.frame_buffer,
        address,
        frames: taken,
        in_use: memory.tracker.counts().in_use,
        replayed: 0,
        lost: 0,
    };
    Ok((console, report))
}
