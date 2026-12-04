//! The controlled disk demo's three serial commands. The hardware and the
//! disk stay with the caller. Host tests drive the same session loop.

#![forbid(unsafe_code)]

use crate::test_file::ShortName;
use crate::timing::{Counter, Tally, turn_limit};
use bismuth_timers::{Rate, Rounding};

const WAIT_NS: u64 = 30_000_000_000;
const LINES: usize = 8;
const INPUT_BYTES: usize = 512;
const LINE_BYTES: usize = 32;

/// The only requests that may reach the disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    List,
    Cat(ShortName),
}

/// Run at most eight lines, including rejected ones. A command returns
/// false after a device error: no more input or disk requests are allowed.
pub fn run(
    rate: Rate,
    counter: Counter,
    mut clock: impl FnMut() -> u64,
    mut receive: impl FnMut() -> Option<u8>,
    mut emit: impl FnMut(&str),
    mut command: impl FnMut(Command) -> bool,
) {
    let ticks = rate.to_ticks(WAIT_NS, Rounding::Up).unwrap_or(0);
    let mut remaining = INPUT_BYTES;
    let mut after_cr = false;
    for _ in 0..LINES {
        emit("BISMUTH KERNEL CONSOLE ready\n");
        let mut tally = Tally::new(counter, clock());
        let mut bytes = [0; LINE_BYTES];
        let mut len = 0;
        let mut invalid = false;
        let mut turns = turn_limit(WAIT_NS);
        loop {
            if turns == 0 || !matches!(tally.advance(clock()), Ok(now) if now < ticks) {
                emit("BISMUTH KERNEL CONSOLE timeout\n");
                return;
            }
            turns -= 1;
            let Some(byte) = receive() else {
                core::hint::spin_loop();
                continue;
            };
            remaining -= 1;
            let paired = after_cr && byte == b'\n';
            after_cr = byte == b'\r';
            if !paired && matches!(byte, b'\r' | b'\n') {
                break;
            }
            if remaining == 0 {
                emit("BISMUTH KERNEL CONSOLE limit\n");
                return;
            }
            if paired {
                continue;
            }
            if len == bytes.len() || !(b' '..=b'~').contains(&byte) {
                // Drain to the terminator. Never execute a prefix or suffix.
                invalid = true;
            } else {
                bytes[len] = byte;
                len += 1;
            }
        }
        let request = match &bytes[..len] {
            b"ls" if !invalid => Some(Command::List),
            [b'c', b'a', b't', b' ', name @ ..] if !invalid => {
                ShortName::parse(name).map(Command::Cat)
            }
            b"exit" if !invalid => {
                emit("BISMUTH KERNEL CONSOLE exit\n");
                return;
            }
            _ => None,
        };
        if let Some(request) = request {
            if !command(request) {
                return;
            }
        } else {
            emit("BISMUTH KERNEL CONSOLE rejected\n");
        }
        if remaining == 0 {
            break;
        }
    }
    emit("BISMUTH KERNEL CONSOLE limit\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: &str = "BISMUTH KERNEL CONSOLE ready\n";
    const EXIT: &str = "BISMUTH KERNEL CONSOLE exit\n";
    const REJECTED: &str = "BISMUTH KERNEL CONSOLE rejected\n";
    const LIMIT: &str = "BISMUTH KERNEL CONSOLE limit\n";
    const TIMEOUT: &str = "BISMUTH KERNEL CONSOLE timeout\n";

    fn session(input: &[u8], success: bool) -> (Vec<Command>, String, usize) {
        let mut requests = Vec::new();
        let mut output = String::new();
        let mut read = 0;
        let mut time = 0;
        run(
            Rate::hz(1000).unwrap(),
            Counter::Up64,
            || {
                time += 1;
                time
            },
            || {
                let byte = input.get(read).copied();
                read += 1;
                byte
            },
            |s| output.push_str(s),
            |request| {
                requests.push(request);
                success
            },
        );
        (requests, output, read)
    }

    #[test]
    fn only_complete_exact_commands_dispatch_and_exit_stops_input() {
        let input = b"cat HELLO.TXT\r\nls\rcat EXTRA.BIN\nexit\nls\n";
        let (calls, output, read) = session(input, true);
        assert_eq!(
            calls,
            [
                Command::Cat(ShortName::parse(b"HELLO.TXT").unwrap()),
                Command::List,
                Command::Cat(ShortName::parse(b"EXTRA.BIN").unwrap()),
            ]
        );
        assert_eq!(output, [READY, READY, READY, READY, EXIT].concat());
        assert_eq!(&input[read..], b"ls\n");
        assert_eq!(
            session(b"ls\ncat HELLO.TXT\n", false),
            (vec![Command::List], READY.into(), 3)
        );
    }

    #[test]
    fn cat_passes_the_exact_short_name_and_stops_on_a_disk_error() {
        let input = b"cat A\ncat AZ09_-12.3_X\r\ncat STALE.TXT\nexit\n";
        let (calls, output, _) = session(input, true);
        assert_eq!(
            calls,
            [
                Command::Cat(ShortName::parse(b"A").unwrap()),
                Command::Cat(ShortName::parse(b"AZ09_-12.3_X").unwrap()),
                Command::Cat(ShortName::parse(b"STALE.TXT").unwrap()),
            ]
        );
        assert_eq!(output, [READY, READY, READY, READY, EXIT].concat());
        assert_eq!(session(input, false), (vec![calls[0]], READY.into(), 6));
    }

    #[test]
    fn malformed_lines_never_execute_a_prefix_or_suffix() {
        for bad in [
            &b"ls\0"[..],
            b"\x80ls",
            b"l\ts",
            b"cat hello.txt",
            b"cat ../BAD",
            b"cat A/B",
            b"cat A\\B",
            b"cat *.TXT",
            b"cat A?",
            b"cat",
            b"cat ",
            b"cat  A",
            b"cat A ",
            b"cat A B",
            b"cat .TXT",
            b"cat A.",
            b"cat A.B.C",
            b"cat 123456789",
            b"cat A.1234",
            b"cat A\0",
            b"cat \xffA",
            b"cat A\tB",
            b"CAT A",
            b"ls ",
            b"",
            b"exit\x7f",
            b"                                ls",
            b"ls                                ",
        ] {
            let input = [bad, b"\r\nls\nexit\r"].concat();
            let (calls, output, _) = session(&input, true);
            assert_eq!(calls, [Command::List], "{bad:?}");
            assert_eq!(output, [READY, REJECTED, READY, READY, EXIT].concat());
        }
    }

    #[test]
    fn the_eighth_line_and_the_last_input_byte_bound_the_session() {
        let (calls, output, read) = session(&b"ls\n".repeat(9), true);
        assert_eq!(calls, [Command::List; 8]);
        assert_eq!(read, 24);
        assert_eq!(output, READY.repeat(8) + LIMIT);
        let (calls, output, read) = session(&[b'x'; 513], true);
        assert!(calls.is_empty());
        assert_eq!(read, 512);
        assert_eq!(output, READY.to_owned() + LIMIT);
        let mut input = vec![b'x'; 511];
        input.extend_from_slice(b"\nls\n");
        assert_eq!(
            session(&input, true),
            (vec![], [READY, REJECTED, LIMIT].concat(), 512)
        );
    }

    #[test]
    fn input_does_not_restart_the_deadline_and_a_broken_clock_stops_waiting() {
        for readings in [[0, 28, 29, 30], [0, 28, 29, 27]] {
            let mut ticks = readings.into_iter();
            let mut input = b"ls\n".iter().copied();
            let mut output = String::new();
            run(
                Rate::hz(1).unwrap(),
                Counter::Up64,
                || ticks.next().unwrap(),
                || input.next(),
                |s| output.push_str(s),
                |_| panic!("unexpected disk command"),
            );
            assert_eq!(output, READY.to_owned() + TIMEOUT);
            assert_eq!(input.next(), Some(b'\n'));
        }
        let (calls, output, read) = session(b"ls", true);
        assert!(calls.is_empty());
        assert_eq!(output, READY.to_owned() + TIMEOUT);
        assert_eq!(read, 29_999);
    }
}
