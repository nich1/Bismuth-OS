//! The boot test's view of the screen: QEMU's monitor, through which it
//! asks for a picture of the display (`screendump`, a binary PPM file) and
//! ends QEMU; the reading of that file; the kernel's lines rendered on the
//! development machine by the `display` library at the kernel's scale and
//! colours (`kernel/src/screen.rs`); and the comparison of the two.
//!
//! QEMU's monitor is reached over TCP: the test listens on a free port of
//! the loopback address before it starts QEMU, and QEMU, given
//! `-monitor tcp:127.0.0.1:<port>`, connects to it as a client, so no port
//! has to be guessed free and no other program can take it in between.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use bismuth_display::{ModeInformation, ReadingConsole, Surface, covered};

use crate::Result;
use crate::kernel_screen;

/// The prompt QEMU's human monitor prints when it is ready for a command.
const PROMPT: &[u8] = b"(qemu) ";

/// How long a monitor command may take.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

/// A listening socket for QEMU's monitor to connect to.
pub struct Listener {
    listener: TcpListener,
}

impl Listener {
    /// Listens on a free port of the loopback address.
    pub fn new() -> Result<Listener> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("could not listen for QEMU's monitor: {error}"))?;
        Ok(Listener { listener })
    }

    /// QEMU's arguments that make its monitor connect here.
    pub fn qemu_args(&self) -> Result<[String; 2]> {
        let port = self
            .listener
            .local_addr()
            .map_err(|error| format!("could not read the monitor's port: {error}"))?
            .port();
        Ok(["-monitor".into(), format!("tcp:127.0.0.1:{port}")])
    }

    /// Waits up to `limit` for QEMU to connect, and returns the monitor
    /// once it has printed its first prompt.
    pub fn accept(&self, limit: Duration) -> Result<Monitor> {
        self.listener
            .set_nonblocking(true)
            .map_err(|error| format!("could not poll for QEMU's monitor: {error}"))?;
        let deadline = Instant::now() + limit;
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("QEMU's monitor did not connect".into());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(format!("QEMU's monitor did not connect: {error}")),
            }
        };
        stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(Duration::from_millis(200))))
            .map_err(|error| format!("could not set up QEMU's monitor: {error}"))?;
        let mut monitor = Monitor {
            stream,
            seen: Vec::new(),
        };
        monitor.wait_for_prompts(1)?;
        Ok(monitor)
    }
}

/// QEMU's human monitor, connected.
pub struct Monitor {
    stream: TcpStream,
    /// Everything it has printed.
    seen: Vec<u8>,
}

impl Monitor {
    fn prompts(&self) -> usize {
        self.seen
            .windows(PROMPT.len())
            .filter(|window| *window == PROMPT)
            .count()
    }

    /// Reads until the monitor has printed `count` prompts in all.
    fn wait_for_prompts(&mut self, count: usize) -> Result<()> {
        let deadline = Instant::now() + COMMAND_LIMIT;
        let mut chunk = [0u8; 4096];
        while self.prompts() < count {
            if Instant::now() >= deadline {
                return Err(format!(
                    "QEMU's monitor did not answer: {}",
                    String::from_utf8_lossy(&self.seen)
                ));
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("QEMU's monitor closed".into()),
                Ok(read) => self.seen.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(format!("could not read QEMU's monitor: {error}")),
            }
        }
        Ok(())
    }

    /// Runs one command and waits until it is done (the next prompt).
    pub fn command(&mut self, command: &str) -> Result<()> {
        let wanted = self.prompts() + 1;
        self.stream
            .write_all(format!("{command}\n").as_bytes())
            .map_err(|error| format!("could not write to QEMU's monitor: {error}"))?;
        self.wait_for_prompts(wanted)
    }

    /// Writes a picture of the display to `path`, relative to the folder
    /// QEMU runs in, and returns the file's bytes.
    pub fn screendump(&mut self, root: &Path, path: &str) -> Result<Vec<u8>> {
        let full = root.join(path);
        // The monitor also returns a prompt on failure. Never read a
        // previous picture as the result of a failed command.
        if let Err(error) = std::fs::remove_file(&full)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("could not remove old picture at {path}: {error}"));
        }
        self.command(&format!("screendump {path}"))?;
        std::fs::read(&full).map_err(|error| format!("QEMU wrote no picture at {path}: {error}"))
    }

    /// A picture of the display once it has stopped changing: taken until
    /// two in a row, `gap` apart, are the same, at most `tries` times after
    /// the first ([`settle`]). The kernel draws a line on the screen just
    /// after its newline has gone to the serial port, so the test, which
    /// waits for the serial port, can ask a moment too soon; once the
    /// kernel has halted the screen is still.
    pub fn settled_screendump(
        &mut self,
        root: &Path,
        path: &str,
        gap: Duration,
        tries: usize,
    ) -> Result<Vec<u8>> {
        settle(
            tries,
            || self.screendump(root, path),
            || std::thread::sleep(gap),
        )
    }

    /// Ends QEMU.
    pub fn quit(&mut self) {
        // QEMU closes the connection as it exits, so there is no prompt to
        // wait for, and a failed write means it has gone already.
        let _ = self.stream.write_all(b"quit\n");
    }
}

/// The decision behind [`Monitor::settled_screendump`]: takes a picture
/// with `take`, then up to `tries` more, calling `wait` before each, and
/// gives back the first that is the same as the one just before it. Fails
/// with the first error `take` gives, or if no two in a row were the same
/// (`tries + 1` pictures in all).
pub fn settle(
    tries: usize,
    mut take: impl FnMut() -> Result<Vec<u8>>,
    mut wait: impl FnMut(),
) -> Result<Vec<u8>> {
    let mut last = take()?;
    for _ in 0..tries {
        wait();
        let next = take()?;
        if next == last {
            return Ok(next);
        }
        last = next;
    }
    Err(format!("the screen kept changing over {tries} pictures"))
}

/// A picture: its size and its pixels, three bytes each, red, green and
/// blue, row by row from the top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Reads a binary PPM file (`P6`, a maximum value of 255), the format of
/// QEMU's `screendump`.
pub fn read_ppm(bytes: &[u8]) -> Result<Picture> {
    let mut fields = Vec::new();
    let mut at = 0;
    while fields.len() < 4 {
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if bytes.get(at) == Some(&b'#') {
            while bytes.get(at).is_some_and(|byte| *byte != b'\n') {
                at += 1;
            }
            continue;
        }
        let start = at;
        while bytes
            .get(at)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            at += 1;
        }
        if start == at {
            return Err("the picture's header is cut short".into());
        }
        fields.push(String::from_utf8_lossy(&bytes[start..at]).into_owned());
    }
    // One whitespace byte ends the header.
    at += 1;
    let number = |text: &str| {
        text.parse::<u32>()
            .map_err(|_| format!("the picture's header has {text:?} for a number"))
    };
    if fields[0] != "P6" || number(&fields[3])? != 255 {
        return Err(format!(
            "the picture is not a P6 file with 255 levels: {fields:?}"
        ));
    }
    let (width, height) = (number(&fields[1])?, number(&fields[2])?);
    let size = width as usize * height as usize * 3;
    let rgb = bytes
        .get(at..at + size)
        .ok_or("the picture's pixels are cut short")?
        .to_vec();
    Ok(Picture { width, height, rgb })
}

/// Writes `picture` as a binary PPM file.
pub fn ppm(picture: &Picture) -> Vec<u8> {
    let mut out = format!("P6\n{} {}\n255\n", picture.width, picture.height).into_bytes();
    out.extend_from_slice(&picture.rgb);
    out
}

/// The mode the kernel draws in, as QEMU's firmware reports it and the
/// boot stage's line shows: `width` by `height`, blue-green-red, no
/// padding at the end of a line.
pub fn mode(width: u32, height: u32) -> ModeInformation {
    ModeInformation {
        version: 0,
        horizontal_resolution: width,
        vertical_resolution: height,
        pixel_format: bismuth_display::pixel_format::BLUE_GREEN_RED_RESERVED,
        red_mask: 0,
        green_mask: 0,
        blue_mask: 0,
        reserved_mask: 0,
        pixels_per_scan_line: width,
    }
}

/// `text` as the kernel's console must draw it on a cleared screen of
/// `mode`, at the scale and in the colours `kernel/src/screen.rs` picks, as
/// a picture.
///
/// Drawn by the display library's `ReadingConsole`, the console as it was
/// before it kept a grid, which scrolls by moving pixels and draws glyphs
/// its own way, not by the `Console` the kernel uses: a mistake in the
/// console's grid, its scroll or its glyph drawing is then in the screen
/// QEMU shows and not in this picture. The reading console's cells cover
/// the whole screen, so a mode where the kernel's grid covers less is
/// refused.
pub fn render(mode: &ModeInformation, text: &str) -> Result<Picture> {
    let display = bismuth_handoff::Display {
        frame_buffer: 0,
        size: u64::from(mode.pixels_per_scan_line) * u64::from(mode.vertical_resolution) * 4,
        mode: mode.to_bytes(),
    };
    let checked = kernel_screen::check(&display)
        .map_err(|error| format!("the kernel would not draw in this mode: {error:?}"))?;
    let mut bytes = vec![0u8; checked.layout.size()];
    let surface = Surface::new(&mut bytes, checked.layout)
        .map_err(|error| format!("no surface: {error:?}"))?;
    let mut console = ReadingConsole::new(
        surface,
        checked.scale,
        kernel_screen::FOREGROUND,
        kernel_screen::BACKGROUND,
    )
    .map_err(|error| format!("no console: {error:?}"))?;
    let (columns, rows) = console.size();
    if covered(columns, rows, kernel_screen::GRID_CELLS) != (columns, rows) {
        return Err(format!(
            "the kernel's grid covers less than the {columns} by {rows} cells of this mode"
        ));
    }
    console.clear();
    for character in text.chars() {
        console.write_char(character);
    }
    let surface = console.into_surface();
    let (width, height) = (surface.width(), surface.height());
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        for x in 0..width {
            let [blue, green, red, _] = surface.pixel(x, y).unwrap_or(0).to_le_bytes();
            rgb.extend([red, green, blue]);
        }
    }
    Ok(Picture { width, height, rgb })
}

/// Whether `seen` is `expected`, pixel for pixel, or where they first
/// differ and how many pixels do.
pub fn compare(seen: &Picture, expected: &Picture) -> Result<()> {
    if (seen.width, seen.height) != (expected.width, expected.height) {
        return Err(format!(
            "the screen is {} by {}, not {} by {}",
            seen.width, seen.height, expected.width, expected.height
        ));
    }
    let differ: Vec<usize> = seen
        .rgb
        .chunks_exact(3)
        .zip(expected.rgb.chunks_exact(3))
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(index, _)| index)
        .collect();
    match differ.first() {
        None => Ok(()),
        Some(&first) => {
            let width = seen.width as usize;
            let pixel = |picture: &Picture| {
                let at = first * 3;
                format!("{:02x?}", &picture.rgb[at..at + 3])
            };
            Err(format!(
                "{} pixels differ, the first at x={} y={}: {} on the screen, {} expected",
                differ.len(),
                first % width,
                first / width,
                pixel(seen),
                pixel(expected)
            ))
        }
    }
}

/// What the kernel printed in `serial`, QEMU's serial output: everything
/// from its first line (`first`) on, with the carriage returns the serial
/// writer adds before each newline taken out again.
pub fn kernel_text(serial: &str, first: &str) -> Option<String> {
    let start = serial.find(first)?;
    Some(serial[start..].replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CaptureDir(std::path::PathBuf);

    impl CaptureDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "bismuth-capture-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for CaptureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // The peer returns a prompt even when it writes no image, as QEMU does.
    // Count commands until the real monitor closes its end of the connection.
    fn capture(dir: &Path, write_picture: bool) -> (Result<Vec<u8>>, usize) {
        use std::io::{BufRead, BufReader};
        let listener = Listener::new().unwrap();
        let limit = Duration::from_secs(5);
        let socket =
            TcpStream::connect_timeout(&listener.listener.local_addr().unwrap(), limit).unwrap();
        socket.set_read_timeout(Some(limit)).unwrap();
        socket.set_write_timeout(Some(limit)).unwrap();
        std::thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let mut peer = BufReader::new(socket);
                peer.get_mut().write_all(PROMPT).unwrap();
                let mut count = 0;
                loop {
                    let mut line = String::new();
                    if peer.read_line(&mut line).unwrap() == 0 {
                        return count;
                    }
                    assert_eq!(line, "screendump test.ppm\n");
                    count += 1;
                    if write_picture {
                        let path = dir.join("test.ppm");
                        assert!(!path.exists(), "old picture still present at capture");
                        std::fs::write(path, b"fresh").unwrap();
                    }
                    peer.get_mut().write_all(PROMPT).unwrap();
                }
            });
            let mut monitor = listener.accept(limit).unwrap();
            let result = monitor.settled_screendump(dir, "test.ppm", Duration::ZERO, 1);
            drop(monitor);
            (result, peer.join().unwrap())
        })
    }

    #[test]
    fn capture_replaces_old_bytes_and_requires_a_new_picture() {
        let dir = CaptureDir::new();
        let file = dir.0.join("test.ppm");
        assert_eq!(capture(&dir.0, true), (Ok(b"fresh".to_vec()), 2));
        std::fs::write(&file, b"old").unwrap();
        assert_eq!(capture(&dir.0, true), (Ok(b"fresh".to_vec()), 2));
        let (result, commands) = capture(&dir.0, false);
        assert_eq!(commands, 1);
        assert!(
            result
                .unwrap_err()
                .starts_with("QEMU wrote no picture at test.ppm: ")
        );
        assert!(!file.exists());
    }

    #[test]
    fn capture_stops_before_the_command_if_removal_fails() {
        let dir = CaptureDir::new();
        let path = dir.0.join("test.ppm");
        std::fs::create_dir(&path).unwrap();
        let (result, commands) = capture(&dir.0, false);
        assert_eq!(commands, 0);
        assert!(
            result
                .unwrap_err()
                .starts_with("could not remove old picture at test.ppm: ")
        );
        assert!(path.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn capture_cannot_settle_on_a_locked_readable_picture() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = CaptureDir::new();
        let path = dir.0.join("test.ppm");
        std::fs::write(&path, b"old").unwrap();
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let (result, commands) = capture(&dir.0, false);
        assert!(
            result
                .unwrap_err()
                .starts_with("could not remove old picture at test.ppm: ")
        );
        assert_eq!(commands, 0);
        assert_eq!(std::fs::read(path).unwrap(), b"old");
    }

    #[test]
    fn a_ppm_file_reads_back() {
        let picture = Picture {
            width: 3,
            height: 2,
            rgb: (0..18).collect(),
        };
        assert_eq!(read_ppm(&ppm(&picture)), Ok(picture.clone()));
        // A comment in the header, as some writers add, and other spacing.
        // Comments of odd and even lengths.
        for comment in ["# QEMU", "# QEMU!"] {
            let mut commented = format!("P6 {comment}\n3\t2\n255\n").into_bytes();
            commented.extend(0..18u8);
            assert_eq!(read_ppm(&commented), Ok(picture.clone()), "{comment}");
        }
        // Each refused with every byte the pixels need there, so only the
        // header is wrong; and pixels cut short.
        for header in ["P3\n3 2\n255\n", "P6\n3 2\n65535\n", "P5\n3 2\n255\n"] {
            let mut bad = header.as_bytes().to_vec();
            bad.extend([0u8; 36]);
            assert!(read_ppm(&bad).is_err(), "{header:?}");
        }
        for bad in [&b"P6\n3 2\n255\n\x00\x01"[..], b"P6\n3"] {
            assert!(read_ppm(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_rendering_is_the_kernels_console_in_its_colours() {
        let mode = mode(1280, 800);
        let picture = render(&mode, "BISMUTH\nA").expect("rendered");
        assert_eq!((picture.width, picture.height), (1280, 800));
        let at = |x: usize, y: usize| {
            let i = (y * 1280 + x) * 3;
            [picture.rgb[i], picture.rgb[i + 1], picture.rgb[i + 2]]
        };
        let background = kernel_screen::BACKGROUND;
        let foreground = kernel_screen::FOREGROUND;
        let paper = [background.red, background.green, background.blue];
        let ink = [foreground.red, foreground.green, foreground.blue];
        // Column 0 of a cell is always empty; the far corner is cleared.
        assert_eq!(at(0, 5), paper);
        assert_eq!(at(1279, 799), paper);
        // Some ink in the first cell, `B`, and in the second line's `A`.
        assert!((0..8).any(|x| (0..16).any(|y| at(x, y) == ink)));
        assert!((0..8).any(|x| (16..32).any(|y| at(x, y) == ink)));
        assert!((0..8).all(|x| (32..48).all(|y| at(x, y) == paper)));
        // Every pixel is one of the two colours.
        assert!(picture.rgb.chunks_exact(3).all(|p| p == paper || p == ink));
    }

    #[test]
    fn a_comparison_names_the_first_difference() {
        let mode = mode(1280, 800);
        let expected = render(&mode, "BISMUTH KERNEL OK\n").unwrap();
        assert_eq!(compare(&expected, &expected), Ok(()));
        let mut seen = expected.clone();
        let at = (17 * 1280 + 3) * 3;
        seen.rgb[at] ^= 1;
        assert_eq!(
            compare(&seen, &expected),
            Err(format!(
                "1 pixels differ, the first at x=3 y=17: {:02x?} on the screen, {:02x?} expected",
                &seen.rgb[at..at + 3],
                &expected.rgb[at..at + 3]
            ))
        );
        let other = render(&self::mode(640, 480), "").unwrap();
        assert!(compare(&other, &expected).is_err());
        // A picture one line shorter whose pixels all agree is still not
        // the same picture.
        let mut shorter = expected.clone();
        shorter.height -= 1;
        shorter.rgb.truncate(1280 * 799 * 3);
        assert_eq!(
            compare(&shorter, &expected),
            Err("the screen is 1280 by 799, not 1280 by 800".to_string())
        );
    }

    /// What [`settle`] gives with pictures `pictures` (an `Err` for a
    /// failed capture), and how many it took and waited.
    fn settled(tries: usize, pictures: &[Result<u8>]) -> (Result<Vec<u8>>, usize, usize) {
        let mut taken = 0;
        let mut waited = 0;
        let result = settle(
            tries,
            || {
                let picture = pictures
                    .get(taken)
                    .cloned()
                    .expect("asked for a picture too many");
                taken += 1;
                picture.map(|byte| vec![byte])
            },
            || waited += 1,
        );
        (result, taken, waited)
    }

    #[test]
    fn the_screen_counts_as_settled_at_two_same_pictures_in_a_row() {
        // The same twice from the start: two pictures, one wait.
        assert_eq!(settled(20, &[Ok(1), Ok(1)]), (Ok(vec![1]), 2, 1));
        // A change, then still: the later picture.
        assert_eq!(settled(20, &[Ok(1), Ok(2), Ok(2)]), (Ok(vec![2]), 3, 2));
        // The same picture twice but not in a row does not count.
        assert_eq!(
            settled(20, &[Ok(1), Ok(2), Ok(1), Ok(1)]),
            (Ok(vec![1]), 4, 3)
        );
        // Settling on the last try allowed: `tries` pictures after the
        // first.
        assert_eq!(settled(2, &[Ok(1), Ok(2), Ok(2)]), (Ok(vec![2]), 3, 2));
        // Never still within the tries: no more pictures than allowed.
        let changing = [Ok(1), Ok(2), Ok(3), Ok(4)];
        assert_eq!(
            settled(3, &changing),
            (
                Err("the screen kept changing over 3 pictures".to_string()),
                4,
                3
            )
        );
        // No tries: one picture, never settled.
        assert_eq!(settled(0, &[Ok(1)]).1, 1);
        assert!(settled(0, &[Ok(1)]).0.is_err());
        // A capture that fails ends it with its error, first or later.
        let failed = || Err("no picture".to_string());
        assert_eq!(
            settled(20, &[failed()]),
            (failed().map(|b: u8| vec![b]), 1, 0)
        );
        assert_eq!(
            settled(20, &[Ok(1), failed()]),
            (failed().map(|b: u8| vec![b]), 2, 1)
        );
    }

    #[test]
    fn the_kernels_text_starts_at_its_first_line() {
        let serial =
            "BISMUTH BOOT OK\r\nBISMUTH KERNEL JUMP x\r\nBISMUTH KERNEL TABLES OK\r\nB\r\n";
        assert_eq!(
            kernel_text(serial, "BISMUTH KERNEL TABLES OK").as_deref(),
            Some("BISMUTH KERNEL TABLES OK\nB\n")
        );
        assert_eq!(kernel_text(serial, "nothing"), None);
    }
}
