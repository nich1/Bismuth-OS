//! The one place a line the kernel prints reaches the screen: the serial
//! writer (`serial::Com1::write_str`), which every line goes through, the
//! fault report and the panic handler's among them, hands each piece of
//! text here after it has sent it to the serial port. The pieces are
//! collected (`screen::Line`) and a line goes on only once its newline has
//! come, so it is all on the serial port before any of it is drawn. Until
//! the screen is ready the lines are kept in a small buffer
//! (`screen::Early`); [`start`] maps the frame buffer, clears it, draws
//! what was kept and from then on draws every line on a console. The
//! console keeps its text in a grid of cells in ordinary memory, lent to
//! it once from a static of its own ([`GRID`]), and draws from that:
//! nothing the kernel builds reads the frame buffer (`docs/kernel.md`,
//! "The screen"). Without a screen it does nothing more.
//!
//! The line and the console live in one static behind a flag that is
//! taken, never waited for: text that arrives while the flag is held (a
//! fault or panic inside the console code itself, or the report of a
//! non-maskable interrupt or machine check that interrupted it) is neither
//! collected nor drawn, and the console is never entered twice. The serial
//! port has it already. A fault inside the console code leaves the flag
//! held for good, so the screen stays as it was and everything after goes
//! to the serial port only.

use core::cell::UnsafeCell;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};

use bismuth_display::Console;
#[cfg(not(test))]
use bismuth_display::Surface;

#[cfg(test)]
use crate::kernel_screen::{Early, Line};
#[cfg(not(test))]
use crate::lend::LendOnce;
#[cfg(not(test))]
use crate::physical::{OwnTables, Physical};
#[cfg(not(test))]
use crate::screen::{self, Early, Line, Report, ScreenError};
#[cfg(not(test))]
use crate::space::{self, DeviceArea, DeviceError};
#[cfg(not(test))]
use crate::{Memory, cpu, device, serial};

/// Where whole lines go besides the serial port. There is one, in a
/// static, so its size is its largest variant's whatever it holds: 4 KiB
/// of the kernel's writable data.
#[allow(clippy::large_enum_variant)]
enum State {
    /// Kept until the screen is ready.
    Early(Early),
    /// Drawn on the screen.
    Shown(Console<'static>),
    /// Nowhere: there is no screen, or it could not be used.
    Off,
}

/// The line being collected and where whole lines go: 512 bytes and the
/// state's 4 KiB.
struct Mirror {
    line: Line,
    state: State,
}

/// The line and the state, behind the flag that makes using them
/// exclusive.
struct Shared {
    taken: AtomicBool,
    mirror: UnsafeCell<Mirror>,
}

// SAFETY: `mirror` is only reached through `with`, which first takes
// `taken` with an atomic swap and gives up if it was already taken, so at
// most one `&mut Mirror` exists at any time, whatever runs, an interrupt
// or exception handler on this processor included. The kernel runs on one
// processor; on more, the swap and the release store still order the
// accesses.
unsafe impl Sync for Shared {}

static SHARED: Shared = Shared {
    taken: AtomicBool::new(false),
    mirror: UnsafeCell::new(Mirror {
        line: Line::new(),
        state: State::Early(Early::new()),
    }),
};

/// The console's grid of cells, [`screen::GRID_CELLS`] bytes, lent once,
/// for good, to the one console (`lend::LendOnce`), which then lives in
/// the mirror's state and is used only under the mirror's flag. The
/// grid's own flag is taken once, when the screen is set up, and never
/// again, so nothing, a fault report included, ever waits on it. All zero
/// until then, so it takes no room in the kernel file.
#[cfg(not(test))]
static GRID: LendOnce<[u8; screen::GRID_CELLS]> = LendOnce::new([0; screen::GRID_CELLS]);

/// Runs `work` on the line and the state if the flag can be taken at once;
/// otherwise does nothing.
fn with(work: impl FnOnce(&mut Mirror)) {
    if SHARED.taken.swap(true, Ordering::Acquire) {
        return;
    }
    // SAFETY: the swap took the flag, so nothing else holds a reference to
    // the mirror until it is given back below (see the `Sync` impl).
    work(unsafe { &mut *SHARED.mirror.get() });
    SHARED.taken.store(false, Ordering::Release);
}

/// Collects `text`, which the serial writer has just sent, and draws each
/// line it completes on the screen, or keeps it until the screen is ready.
pub fn text(text: &str) {
    with(|Mirror { line, state }| {
        if matches!(state, State::Off) {
            return;
        }
        line.push(text, &mut |whole| match state {
            State::Early(early) => early.push(whole),
            // The console's `write_str` never fails.
            State::Shown(console) => {
                let _ = console.write_str(whole);
            }
            State::Off => {}
        });
    });
}

/// Stops keeping text: there will be no screen.
fn off() {
    with(|mirror| mirror.state = State::Off);
}

/// Puts `console` in use: clears the screen, draws what was kept (ended
/// with a newline if it was cut short), and from then on draws every line.
/// Returns the bytes kept and the bytes that did not fit the buffer.
fn show(mut console: Console<'static>) -> (u64, u64) {
    let mut counts = (0, 0);
    with(|mirror| {
        console.clear();
        if let State::Early(early) = &mirror.state {
            early.replay(&mut |text| {
                let _ = console.write_str(text);
            });
            counts = early.counts();
        }
        mirror.state = State::Shown(console);
    });
    counts
}

/// Why the screen is not used: a refusal of the mode, or of the mapping.
#[cfg(not(test))]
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
#[cfg(not(test))]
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
            screen::grid_line(&report, &mut out);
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
#[cfg(not(test))]
fn map(
    memory: &mut Memory,
    root: u64,
    area: &mut DeviceArea,
    physical: &Physical,
    display: &bismuth_handoff::Display,
) -> Result<(Console<'static>, Report), Refused> {
    let checked = screen::check(display).map_err(Refused::Screen)?;
    space::check_pat(cpu::pat()).map_err(Refused::Device)?;
    // SAFETY: the regions are the kernel's copy and the map was proved.
    let mut tables = unsafe {
        OwnTables::new(
            physical,
            &mut memory.tracker,
            memory.tables,
            memory.regions.regions(),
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
    let expected = screen::table_frames(
        space::DEVICE_BASE,
        planned.virtual_start(),
        planned.length(),
    );
    if taken != expected {
        return Err(Refused::Screen(ScreenError::Frames { taken, expected }));
    }
    // SAFETY: only for `translate_caching` from `root`, the top-level table
    // in CR3, whose tables are the kernel's and the boot stage's, in
    // memory the map covers; the regions are the kernel's copy.
    let mut reader = unsafe { crate::physical::Tables::new(physical, memory.regions.regions()) };
    let last = planned.length() - bismuth_handoff::PAGE_SIZE;
    let tables_spanned = (0..planned.length()).step_by(bismuth_paging::LARGE_PAGE_SIZE as usize);
    for offset in tables_spanned.chain([last]) {
        // The first page of each 2 MiB of the area the mapping reaches.
        let offset = offset.min(last);
        let found =
            bismuth_paging::translate_caching(&mut reader, root, planned.virtual_start() + offset);
        if reader.outside.is_some() {
            return Err(Refused::Device(DeviceError::NotAsMapped(
                planned.virtual_start() + offset,
            )));
        }
        space::check_mapped(&planned, offset, found).map_err(Refused::Device)?;
    }
    let address = registers.address();
    // SAFETY: the frame buffer is memory, not registers: the firmware's
    // Graphics Output Protocol gives it for drawing into with ordinary
    // reads and writes (UEFI 2.10, section 12.9), and a read changes
    // nothing. Its boot services have ended, so nothing of the firmware's
    // draws there any more. The map of physical memory does not reach it:
    // `device::map` refuses a range that overlaps memory the map covers
    // or shares a 2 MiB block the map maps. Nor does any other mapping of
    // the kernel's: the device area records every physical page it has
    // mapped, so `device::map` refused these pages if an earlier device
    // mapping (the interrupt controllers, the HPET, the PCI buses walked)
    // covered any of them, and refuses any later mapping that would cover
    // one of them (`space::plan`, `DeviceError::Mapped`).
    let bytes = unsafe { device::lend_bytes(registers) }
        .ok_or(Refused::Device(DeviceError::NotAsMapped(address)))?;
    let surface = Surface::new(bytes, checked.layout)
        .map_err(|error| Refused::Screen(ScreenError::Mode(error)))?;
    let cells: &'static mut [u8] = GRID.take().ok_or(Refused::Screen(ScreenError::GridLent))?;
    let console = Console::new(
        surface,
        cells,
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

#[cfg(test)]
mod tests {
    use super::*;

    // The only test of this static: it follows its lifetime from Early through
    // Shown to Off, without resetting it or borrowing its UnsafeCell directly.
    #[test]
    fn routes_replays_draws_refuses_held_flag_and_stops_when_off() {
        fn early_text() -> String {
            let mut result = None;
            with(|mirror| {
                let State::Early(early) = &mirror.state else {
                    panic!("expected early text");
                };
                let mut replay = String::new();
                early.replay(&mut |piece| replay.push_str(piece));
                result = Some(replay);
            });
            assert!(!SHARED.taken.load(Ordering::Acquire));
            result.expect("with must run when the flag is free")
        }

        assert_eq!(early_text(), "");
        text("a");
        assert_eq!(early_text(), "");
        text("b\n");
        assert_eq!(early_text(), "ab\n");
        text("c");
        assert_eq!(early_text(), "ab\n");

        // No reference into the UnsafeCell exists while the flag is set.
        // Even a broken refusal guard therefore cannot alias a live borrow.
        SHARED.taken.store(true, Ordering::Release);
        text("dropped\nunfinished");
        assert!(SHARED.taken.load(Ordering::Acquire));
        SHARED.taken.store(false, Ordering::Release);
        assert_eq!(early_text(), "ab\n");
        text("d\n");
        assert_eq!(early_text(), "ab\ncd\n");

        use crate::kernel_screen::{BACKGROUND, FOREGROUND};
        use bismuth_display::{Layout, ModeInformation, Surface};

        fn layout() -> Layout {
            ModeInformation {
                version: 0,
                horizontal_resolution: 801,
                vertical_resolution: 769,
                pixel_format: 0,
                red_mask: 0,
                green_mask: 0,
                blue_mask: 0,
                reserved_mask: 0,
                pixels_per_scan_line: 801,
            }
            .layout(801 * 769 * 4)
            .unwrap()
        }

        fn dirty_console() -> Console<'static> {
            // Two bounded allocations per console, lent for the static's
            // lifetime. No backing reference is retained or reclaimed.
            let pixels = Box::leak(vec![0xA5; layout().size()].into_boxed_slice());
            let cells = Box::leak(vec![0; 100 * 48].into_boxed_slice());
            Console::new(
                Surface::new(pixels, layout()).unwrap(),
                cells,
                1,
                FOREGROUND,
                BACKGROUND,
            )
            .unwrap()
        }

        fn pixels(console: &Console<'_>) -> Vec<u32> {
            (0..769)
                .flat_map(|y| (0..801).map(move |x| console.surface().pixel(x, y).unwrap()))
                .collect()
        }

        fn shown_pixels(cursor: (u32, u32)) -> Vec<u32> {
            let mut result = None;
            with(|mirror| {
                let State::Shown(console) = &mirror.state else {
                    panic!("expected Shown after show");
                };
                assert_eq!(console.cursor(), cursor);
                // This margin is outside every cell, and must be cleared.
                assert_eq!(
                    console.surface().pixel(800, 768),
                    Some(layout().encode(BACKGROUND))
                );
                result = Some(pixels(console));
            });
            assert!(!SHARED.taken.load(Ordering::Acquire));
            result.expect("with must run when the flag is free")
        }

        // Six bytes already kept. Forty 100-byte lines leave 90 bytes;
        // the final 100-byte line loses ten, including its newline.
        let filler = format!("{}\n", "x".repeat(99));
        for _ in 0..40 {
            text(&filler);
        }
        text(&format!("END{}\n", "y".repeat(96)));
        text("join");
        assert_eq!(show(dirty_console()), (4096, 10));

        // Independent expected text, never obtained from Early::replay.
        // This local console is only a pixel oracle for mirror integration.
        let mut expected_pixels = vec![0; layout().size()];
        let mut expected_cells = vec![0; 100 * 48];
        let mut expected = Console::new(
            Surface::new(&mut expected_pixels, layout()).unwrap(),
            &mut expected_cells,
            1,
            FOREGROUND,
            BACKGROUND,
        )
        .unwrap();
        expected.clear();
        let replay = format!("ab\ncd\n{}END{}\n", filler.repeat(40), "y".repeat(87));
        expected.write_str(&replay).unwrap();
        let replayed = shown_pixels((0, 43));
        assert_eq!(replayed, pixels(&expected));
        assert!(replayed.contains(&layout().encode(FOREGROUND)));

        text("ed");
        assert_eq!(shown_pixels((0, 43)), replayed);
        text("\nnext\n");
        expected.write_str("joined\nnext\n").unwrap();
        assert_eq!(shown_pixels((0, 45)), pixels(&expected));

        // Showing again has no Early buffer to replay, but still clears
        // the fresh dirty console and installs it for subsequent lines.
        assert_eq!(show(dirty_console()), (0, 0));
        assert!(
            shown_pixels((0, 0))
                .iter()
                .all(|&pixel| pixel == layout().encode(BACKGROUND))
        );
        text("fresh\n");
        expected.clear();
        expected.write_str("fresh\n").unwrap();
        assert_eq!(shown_pixels((0, 1)), pixels(&expected));

        text("pending");
        off();
        assert!(!SHARED.taken.load(Ordering::Acquire));
        text("ignored\nignored tail");
        let mut inspected = false;
        with(|mirror| {
            assert!(matches!(mirror.state, State::Off));
            // Flush the existing partial line to observe whether Off let
            // later text into it; this is still under the ordinary gate.
            let mut pending = String::new();
            mirror.line.push("\n", &mut |piece| pending.push_str(piece));
            assert_eq!(pending, "pending\n");
            inspected = true;
        });
        assert!(inspected);
        assert!(!SHARED.taken.load(Ordering::Acquire));
    }
}
