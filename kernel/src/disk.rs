//! The NVMe driver's fourth step, its first read from the disk
//! (`docs/kernel.md`, "Reaching a device", "The first read"): with the
//! controller enabled on the kernel's admin queues, the first active
//! namespace is found and identified, refused if a plain read of it would
//! not give its blocks' bytes as they are; one I/O queue pair is made; the
//! blocks the GPT reader asks for are read, one page at a time, and its
//! outcome printed: the table, and each partition. Every command is sent
//! one at a time and its completion polled for against the clock; on any
//! failure of a command the controller is reset again and its bus mastering
//! turned off, and the frames it was given stay its own for good.
//!
//! This file has no hardware code, so `xtask` also compiles it on the
//! development machine (with `#[path]`) and runs the tests at the bottom,
//! over a fake controller that serves blocks from an image.
//! `kernel/src/storage.rs` gives it the registers, the frames and the
//! clock.

// `xtask` tests the decisions; some items only the kernel uses.
#![cfg_attr(test, allow(dead_code))]

use bismuth_gpt::{self as gpt, BlockSize, Mbr, Outcome, Reader, Step, Table, TableCopy};
use bismuth_nvme::queue::{Pair, Polled};
use bismuth_nvme::{
    ActiveNamespaces, Admin, BlockCount, Capabilities, Command, CommandStatus, Completion,
    ControllerStatus, DataPointer, Identify, IdentifyNamespace, Io, IoQueueId, Queue, QueueCount,
    QueueSize, Transfer, TransferLimit, Version, register,
};
use bismuth_timers::Rounding;

use crate::acpi::Line;
use crate::found::{self, ConfigError, Mastering};
use crate::nvme::{
    self, AdminMemory, Clock, Controller, IdentifyError, Identity, NoFrames, Queues, Reached,
    Reset, ResetError,
};
use crate::pci::{self, Location};
use crate::space::DeviceError;
use crate::timing::{self, Tally};

/// The I/O queue pair's identifier: the first after the admin queues' 0.
pub const IO_QUEUE: u16 = 1;
/// The I/O submission queue's entries at most: one frame of 64-byte
/// entries.
pub const IO_SUBMISSION_ENTRIES: u32 = 64;
/// The I/O completion queue's entries at most: one frame of 16-byte
/// entries.
pub const IO_COMPLETION_ENTRIES: u32 = 256;
/// The bytes of the copy the GPT reader is handed, and so the largest run
/// of blocks it may ask for: the usual entry array of 128 entries of 128
/// bytes, which the `bismuth-gpt` library advises as its limit.
pub const TABLE_BYTES: usize = 16384;
/// The most one Read moves: one 4 KiB memory page, the one PRP1 names with
/// offset 0, so that PRP2 is not used (NVM Express 1.4, Figure 105: PRP2
/// "is reserved if the data transfer does not cross a memory page
/// boundary").
pub const PAGE_BYTES: u64 = 4096;
/// The most runs of blocks the reader is given: it asks for at most eight
/// before it is done (`bismuth_gpt::Reader`), so a ninth step must be its
/// outcome.
pub const MAX_RUNS: usize = 9;
/// The most partitions printed a line each; past them one line says how
/// many more there are.
pub const PARTITION_LINES: usize = 16;

/// What a command sent here is, for its error line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// Identify, CNS 02h, the active namespace list.
    List,
    /// Identify, CNS 00h, the namespace.
    Namespace,
    /// Set Features, Number of Queues.
    QueueCount,
    /// Create I/O Completion Queue.
    CompletionQueue,
    /// Create I/O Submission Queue.
    SubmissionQueue,
}

/// What a turn of a wait for a completion found.
enum Seen {
    Entry(Polled),
    Fatal(u32),
    Refused(DeviceError),
}

/// Sends `command` on `pair`, whose queues are `queues`, rings its tail
/// doorbell and polls its completion queue's head slot until a new entry
/// is there, CSTS read between two empty turns for fatal status, within
/// CAP.TO by `clock` (NVM Express 1.4 gives a command no time limit; the
/// controller's own bound for ready is the one used, as for the Identify
/// Controller command); then the head doorbell is written with the new
/// head, whatever the entry. The entry must be the command's
/// (`bismuth_nvme::queue::Pair::poll`), its status success, and no command
/// may be outstanding after it. The entry is read status dword first, by
/// `nvme::read_completion`. Gives the completion entry.
pub fn send(
    controller: &mut impl Controller,
    queues: &mut impl Queues,
    pair: &mut Pair,
    command: Command,
    capabilities: u64,
    clock: &impl Clock,
) -> Result<Completion, IdentifyError> {
    let cap = Capabilities::read(capabilities);
    let stride = cap.doorbell_stride;
    let id = pair.id();
    let doorbell = |kind| {
        register::doorbell(id, kind, stride)
            .map(|at| at as u64)
            .map_err(|_| IdentifyError::Doorbell)
    };
    let (tail_at, head_at) = (doorbell(Queue::Submission)?, doorbell(Queue::Completion)?);
    let submitted = pair.submit(command).map_err(IdentifyError::Submit)?;
    queues
        .write_submission(submitted.slot, submitted.command.bytes())
        .ok_or(IdentifyError::Slot(submitted.slot))?;
    controller
        .write(tail_at, submitted.tail.into())
        .map_err(IdentifyError::Write)?;
    let limit_ms = u64::from(cap.timeout) * nvme::TIMEOUT_UNIT_MS;
    let ns = limit_ms.saturating_mul(1_000_000);
    let limit = clock.rate().to_ticks(ns, Rounding::Up).unwrap_or(u64::MAX);
    let mut tally = Tally::new(clock.counter(), clock.read());
    let mut last = 0;
    let (_, seen) = timing::wait(
        &mut tally,
        limit,
        timing::turn_limit(ns),
        || clock.read(),
        || {
            let entry =
                Completion::from_bytes(nvme::read_completion(queues, pair.completion_slot()));
            match pair.poll(entry) {
                Polled::Empty => match controller.read(register::CSTS as u64) {
                    Ok(csts) if ControllerStatus::read(csts).fatal => Some(Seen::Fatal(csts)),
                    Ok(csts) => {
                        last = csts;
                        None
                    }
                    Err(error) => Some(Seen::Refused(error)),
                },
                polled => Some(Seen::Entry(polled)),
            }
        },
        || clock.pause(),
    )
    .map_err(IdentifyError::Clock)?;
    let (posted, stray) = match seen {
        Some(Seen::Entry(Polled::Done(posted))) => (posted, None),
        Some(Seen::Entry(Polled::Stray { posted, why })) => (posted, Some(why)),
        Some(Seen::Fatal(csts)) => return Err(IdentifyError::Fatal(csts)),
        Some(Seen::Refused(error)) => return Err(IdentifyError::Read(error)),
        // A turn that finds nothing new goes on waiting, so an empty entry
        // here is the wait's end.
        None | Some(Seen::Entry(Polled::Empty)) => {
            return Err(IdentifyError::Timeout {
                csts: last,
                limit_ms,
            });
        }
    };
    // The slot is given back whatever the entry was.
    controller
        .write(head_at, posted.head.into())
        .map_err(IdentifyError::Write)?;
    let completion = posted.completion;
    if let Some(why) = stray {
        return Err(IdentifyError::Stray {
            why,
            queue: completion.submission_queue(),
            command: completion.command_id(),
            head: completion.submission_head(),
        });
    }
    if let CommandStatus::Failure { code_type, code } = completion.status() {
        return Err(IdentifyError::Failed {
            code_type,
            code,
            do_not_retry: completion.do_not_retry(),
            more: completion.more(),
        });
    }
    if pair.outstanding() != 0 {
        return Err(IdentifyError::Outstanding(pair.outstanding()));
    }
    Ok(completion)
}

/// The namespace the kernel reads: its identifier, its size and capacity
/// in blocks (NSZE, NCAP) and its blocks' size, as a power of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Namespace {
    pub id: u32,
    pub blocks: u64,
    pub capacity: u64,
    pub block_shift: u8,
}

impl Namespace {
    /// Its block size in bytes.
    pub fn block_bytes(&self) -> u64 {
        1 << self.block_shift
    }
}

/// Why no namespace is read. [`NamespaceError::Command`] is a failure of
/// the controller's; the others are refusals of what it said, with the
/// controller as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceError {
    /// The controller's version, VS, is below 1.1, which has no active
    /// namespace list (CNS 02h is a 1.1 value: NVM Express 1.4, 5.15.1,
    /// the note under Figure 244).
    Version(u32),
    /// A command failed.
    Command(Asked, IdentifyError),
    /// The active namespace list is empty.
    NoNamespace,
    /// The first active identifier is above NN, the highest the controller
    /// said it has, or is FFFFFFFEh or FFFFFFFFh.
    Beyond { id: u32, namespaces: u32 },
    /// NSZE is 0: a namespace not formatted, or not active (its data is
    /// then zeros: 5.15.2.1).
    Empty(u32),
    /// NLBAF lists this many formats, more than the 16 NVM Express 1.4
    /// allows (Figure 245): a later revision's namespace, whose format in
    /// use FLBAS bits 3:0 alone may not name.
    Formats(u16),
    /// FLBAS bits 7:5, reserved in 1.4 (Figure 245), read this, not 0.
    FormatReserved(u8),
    /// The LBA format in use has bits 31:26, reserved in 1.4 (Figure 246),
    /// at this, not 0.
    BlockFormatReserved(u8),
    /// DPS bits 7:4, reserved in 1.4 (Figure 245), read this, not 0.
    ProtectionReserved(u8),
    /// FLBAS names a format past NLBAF's count.
    Format { index: u8, count: u16 },
    /// The format's LBADS is not 9 to 16 (0: not available).
    NoBlockSize,
    /// The blocks are 2 ^ this many bytes, not 512 or 4096.
    BlockSize(u8),
    /// The format has metadata, this many bytes a block, at the end of
    /// each block (`extended`) or in a buffer of its own that the Metadata
    /// Pointer would have to name.
    Metadata { bytes: u16, extended: bool },
    /// Protection information is enabled, of this type (DPS bits 2:0).
    Protection(u8),
}

/// Finds and identifies the first active namespace, with Identify commands
/// on the admin queues into the admin data buffer (NVM Express 1.4, 5.15:
/// CNS 02h with NSID 0 for the list, 5.15.2.3; then CNS 00h for the first
/// identifier, 5.15.2.1), and refuses one a plain read would get wrong:
/// a format past NLBAF, blocks other than 512 or 4096 bytes, any metadata
/// (interleaved, it would be read as data; separate, the controller would
/// write it where the Metadata Pointer, left 0, names), or protection
/// information enabled (Figure 245, FLBAS, DPS; Figure 246, MS, LBADS).
pub fn namespace(
    controller: &mut impl Controller,
    admin: &mut impl AdminMemory,
    pair: &mut Pair,
    reached: &Reached,
    identity: &Identity,
    clock: &impl Clock,
) -> Result<Namespace, NamespaceError> {
    let capabilities = reached.values.capabilities;
    let version = Version::read(reached.values.version);
    if (version.major, version.minor) < (1, 1) {
        return Err(NamespaceError::Version(reached.values.version));
    }
    let data = DataPointer {
        prp1: admin.data_buffer(),
        prp2: 0,
    };
    let list = Admin::Identify {
        target: Identify::ActiveNamespaces { after: 0 },
        data,
    }
    .encode();
    send(controller, admin, pair, list, capabilities, clock)
        .map_err(|error| NamespaceError::Command(Asked::List, error))?;
    // SAFETY: `data`'s contract is that the controller writes the buffer no
    // more while the reference lives. What the code establishes: the one
    // command that named the buffer, the Identify just sent, is no longer
    // outstanding (`send` matched a completion to it by its identifier and
    // SQ identifier, and the pair holds no command, which it checked); no
    // I/O queue exists yet, no other command names the buffer and no
    // interrupt message can be sent (MSI and MSI-X were found off), and
    // nothing is sent while the reference lives: it ends with this
    // statement. What it rests on and does not check: that the
    // controller's writes of the command's data reach memory before its
    // write of the completion entry is seen, as for the Identify
    // Controller command (`nvme::identify`, and `docs/kernel.md`,
    // "Reaching a device", "Memory the controller writes"): a premise of
    // PCI Express's ordering of a device's posted writes, which holds only
    // if the completion's write does not carry Relaxed Ordering, not a
    // check.
    let first = ActiveNamespaces::read(unsafe { admin.data() })
        .map_err(|_| NamespaceError::NoNamespace)?
        .next();
    let id = first.ok_or(NamespaceError::NoNamespace)?;
    if id > identity.namespaces || id >= 0xFFFF_FFFE {
        return Err(NamespaceError::Beyond {
            id,
            namespaces: identity.namespaces,
        });
    }
    let ask = Admin::Identify {
        target: Identify::Namespace(id),
        data,
    }
    .encode();
    send(controller, admin, pair, ask, capabilities, clock)
        .map_err(|error| NamespaceError::Command(Asked::Namespace, error))?;
    // SAFETY: as for the list above: the Identify Namespace command, the
    // one command that named the buffer, has completed and the pair holds
    // none; nothing is sent while the reference, which ends with this
    // function, lives; the order of the device's writes is the same
    // premise.
    let read = IdentifyNamespace::read(unsafe { admin.data() });
    let data = read.map_err(|_| NamespaceError::Empty(id))?;
    check(id, &data)
}

/// The refusals of [`namespace`], over the namespace's data.
fn check(id: u32, data: &IdentifyNamespace<'_>) -> Result<Namespace, NamespaceError> {
    let blocks = data.size();
    if blocks == 0 {
        return Err(NamespaceError::Empty(id));
    }
    // What the kernel reads by is the 1.4 text: data that uses what 1.4
    // reserves in the fields that decide a read's layout is refused, since a
    // later revision may have given it a meaning (FLBAS bits 6:5 widen the
    // format index in a later revision, as the verifier recalls it; not in
    // the 1.4 text).
    let (index, count) = (data.format_index(), data.format_count());
    if count > 16 {
        return Err(NamespaceError::Formats(count));
    }
    if data.format_reserved_bits() != 0 {
        return Err(NamespaceError::FormatReserved(data.format_reserved_bits()));
    }
    if u16::from(index) >= count {
        return Err(NamespaceError::Format { index, count });
    }
    if data.block_format_reserved_bits() != 0 {
        return Err(NamespaceError::BlockFormatReserved(
            data.block_format_reserved_bits(),
        ));
    }
    if data.protection_reserved_bits() != 0 {
        return Err(NamespaceError::ProtectionReserved(
            data.protection_reserved_bits(),
        ));
    }
    let format = data
        .block_format()
        .map_err(|_| NamespaceError::NoBlockSize)?;
    if !matches!(format.shift(), 9 | 12) {
        return Err(NamespaceError::BlockSize(format.shift()));
    }
    if format.metadata() != 0 {
        return Err(NamespaceError::Metadata {
            bytes: format.metadata(),
            extended: data.metadata_extended(),
        });
    }
    if data.protection() != 0 {
        return Err(NamespaceError::Protection(data.protection()));
    }
    Ok(Namespace {
        id,
        blocks,
        capacity: data.capacity(),
        block_shift: format.shift(),
    })
}

/// The I/O queues' entries for a controller whose CAP reads
/// `capabilities`: a frame each, or fewer if CAP.MQES allows fewer (3.1.1:
/// MQES, zero-based, is the most an I/O queue may have).
pub fn io_sizes(capabilities: u64) -> (u32, u32) {
    let most = u32::from(Capabilities::read(capabilities).max_entries) + 1;
    (
        IO_SUBMISSION_ENTRIES.min(most),
        IO_COMPLETION_ENTRIES.min(most),
    )
}

/// The I/O queue pair made: the queues granted (Number of Queues, NSQA and
/// NCQA plus one), the queues' and the data buffer's physical addresses,
/// and the entries of each queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoQueues {
    pub granted: (u32, u32),
    pub submission: u64,
    pub completion: u64,
    pub data: u64,
    pub entries: (u32, u32),
}

/// Why the I/O queue pair was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuesError {
    /// Its sizes were refused, before any frame was taken or anything
    /// sent: entries submission and completion.
    Sizes(u32, u32),
    /// Its three frames could not be had; nothing was sent.
    Frames(NoFrames),
    /// A command failed.
    Command(Asked, IdentifyError),
}

/// Makes I/O queue pair 1 in `io`'s frames with admin commands on the
/// admin queues (NVM Express 1.4, 7.6.1, steps 8 to 10): Set Features,
/// Number of Queues, one of each asked for (5.21.1.7: an I/O queue's
/// identifier "shall not exceed the value reported in the Number of Queues
/// feature", which "shall only be issued ... prior to creation of any I/O
/// Submission and/or Completion Queues"); then Create I/O Completion Queue
/// (5.3) with PC set, its frame one contiguous page, and interrupts
/// disabled (IEN 0, IV 0: the kernel polls); then Create I/O Submission
/// Queue (5.4) with PC set, completing to queue 1, priority 00b (used only
/// with weighted round robin, which CC does not select).
pub fn make_queues(
    controller: &mut impl Controller,
    admin: &mut impl Queues,
    pair: &mut Pair,
    io: &impl AdminMemory,
    entries: (u32, u32),
    capabilities: u64,
    clock: &impl Clock,
) -> Result<IoQueues, QueuesError> {
    let cap = Capabilities::read(capabilities);
    let refused = QueuesError::Sizes(entries.0, entries.1);
    let id = IoQueueId::new(IO_QUEUE).map_err(|_| refused)?;
    let submission = QueueSize::new(entries.0, &cap).map_err(|_| refused)?;
    let completion = QueueSize::new(entries.1, &cap).map_err(|_| refused)?;
    let one = QueueCount::new(1).map_err(|_| refused)?;
    let count = Admin::SetNumberOfQueues {
        submission: one,
        completion: one,
    }
    .encode();
    let granted = send(controller, admin, pair, count, capabilities, clock)
        .map_err(|error| QueuesError::Command(Asked::QueueCount, error))?
        .granted_queues();
    let create = Admin::CreateCompletionQueue {
        id,
        size: completion,
        base: io.completion_queue(),
        contiguous: true,
        interrupt: None,
    }
    .encode();
    send(controller, admin, pair, create, capabilities, clock)
        .map_err(|error| QueuesError::Command(Asked::CompletionQueue, error))?;
    let create = Admin::CreateSubmissionQueue {
        id,
        size: submission,
        base: io.submission_queue(),
        contiguous: true,
        completion_queue: id,
    }
    .encode();
    send(controller, admin, pair, create, capabilities, clock)
        .map_err(|error| QueuesError::Command(Asked::SubmissionQueue, error))?;
    Ok(IoQueues {
        granted,
        submission: io.submission_queue(),
        completion: io.completion_queue(),
        data: io.data_buffer(),
        entries,
    })
}

/// Why the table could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// The namespace cannot hold a table (`bismuth_gpt::Disk::new`).
    Disk(gpt::Error),
    /// The largest transfer, this many bytes, holds no whole block.
    Transfer(u64),
    /// The reader asked for blocks past the namespace's end or more bytes
    /// than the copy holds: the first block and the count.
    Outside { first: u64, count: u64 },
    /// A Read command failed, for blocks from `first`.
    Command { first: u64, error: IdentifyError },
    /// The reader refused the bytes it was given.
    Give(gpt::Error),
    /// The reader asked for more than [`MAX_RUNS`] runs.
    Runs,
}

/// How many blocks of 2 ^ `shift` bytes one Read moves: a page's, or fewer
/// if the largest transfer is smaller (MDTS, Figure 247); 0 if it holds no
/// block.
pub fn blocks_per_read(shift: u8, limit: TransferLimit) -> u64 {
    let page = PAGE_BYTES >> shift;
    match limit {
        TransferLimit::Bytes(bytes) => page.min(bytes >> shift),
        TransferLimit::None | TransferLimit::PowerOfTwo(_) => page,
    }
}

/// Reads the partition table of `namespace` with the `bismuth-gpt`
/// reader: for each run of blocks it asks for, checked to lie on the
/// namespace and to fit `buffer`, Read commands (NVM Express 1.4, 6.9:
/// opcode 02h, SLBA in CDW10 and CDW11, NLB zero-based in CDW12 15:0, no
/// protection information, PRP1 the I/O data frame with offset 0 and PRP2
/// 0) on the I/O queue pair, one at a time, each for at most a page of
/// blocks; each completion is waited for against `clock` and only then the
/// frame's bytes copied into `buffer`; then the run is handed over. Gives
/// the reader's outcome, and how many Read commands completed.
#[allow(clippy::too_many_arguments)]
pub fn read_table(
    controller: &mut impl Controller,
    io: &mut impl AdminMemory,
    pair: &mut Pair,
    admin: &Pair,
    namespace: &Namespace,
    limit: TransferLimit,
    buffer: &mut [u8; TABLE_BYTES],
    capabilities: u64,
    clock: &impl Clock,
) -> (Result<Outcome, ReadError>, u32) {
    let mut reads = 0;
    let outcome = read_runs(
        controller,
        io,
        pair,
        admin,
        namespace,
        limit,
        buffer,
        capabilities,
        clock,
        &mut reads,
    );
    (outcome, reads)
}

#[allow(clippy::too_many_arguments)]
fn read_runs(
    controller: &mut impl Controller,
    io: &mut impl AdminMemory,
    pair: &mut Pair,
    admin: &Pair,
    namespace: &Namespace,
    limit: TransferLimit,
    buffer: &mut [u8; TABLE_BYTES],
    capabilities: u64,
    clock: &impl Clock,
    reads: &mut u32,
) -> Result<Outcome, ReadError> {
    let block = namespace.block_bytes();
    let size = BlockSize::from_bytes(block).map_err(ReadError::Disk)?;
    let disk = gpt::Disk::new(size, namespace.blocks).map_err(ReadError::Disk)?;
    let per_read = blocks_per_read(namespace.block_shift, limit);
    if per_read == 0 {
        let TransferLimit::Bytes(bytes) = limit else {
            return Err(ReadError::Transfer(0));
        };
        return Err(ReadError::Transfer(bytes));
    }
    let mut reader = Reader::new(disk, TABLE_BYTES as u64);
    for _ in 0..MAX_RUNS {
        let run = match reader.step() {
            Step::Done(outcome) => return Ok(outcome),
            Step::Read(run) => run,
        };
        let outside = ReadError::Outside {
            first: run.first,
            count: run.count,
        };
        let end = run.first.checked_add(run.count).ok_or(outside)?;
        let bytes = run.bytes(size).ok_or(outside)?;
        if end > namespace.blocks || bytes > TABLE_BYTES as u64 {
            return Err(outside);
        }
        let mut done = 0;
        while done < run.count {
            let count = per_read.min(run.count - done);
            let first = run.first + done;
            let failed = |error| ReadError::Command { first, error };
            // At most a page of blocks, 1 to 8.
            let blocks = BlockCount::new(count as u32).map_err(|_| outside)?;
            let command = Io::Read(Transfer {
                namespace: namespace.id,
                start: first,
                blocks,
                data: DataPointer {
                    prp1: io.data_buffer(),
                    prp2: 0,
                },
            })
            .encode();
            send(controller, io, pair, command, capabilities, clock).map_err(failed)?;
            if admin.outstanding() != 0 {
                return Err(failed(IdentifyError::Outstanding(admin.outstanding())));
            }
            *reads += 1;
            let length = (count * block) as usize;
            let at = (done * block) as usize;
            // SAFETY: `data`'s contract is that the controller writes the
            // I/O data frame no more while the reference lives. What the
            // code establishes: the one command that named the frame, the
            // Read just sent, is no longer outstanding (`send` matched its
            // completion by identifier and SQ identifier and the I/O pair
            // holds no command, which it checked), the admin pair holds
            // none either (checked just above), so no command names the
            // frame; it is neither queue; no interrupt message can be sent
            // (MSI and MSI-X were found off); and nothing is sent while the
            // reference lives: it ends with this statement, a copy. What it
            // rests on and does not check: that the controller's writes of
            // the data reach memory before its write of the completion
            // entry is seen, the same premise as for the Identify data
            // (PCI Express's ordering of posted writes, without Relaxed
            // Ordering: `docs/kernel.md`, "Reaching a device", "Memory the
            // controller writes").
            let data = unsafe { io.data() };
            let (Some(from), Some(to)) = (data.get(..length), buffer.get_mut(at..at + length))
            else {
                return Err(outside);
            };
            to.copy_from_slice(from);
            done += count;
        }
        let given = buffer.get(..bytes as usize).ok_or(outside)?;
        reader.give(given).map_err(ReadError::Give)?;
    }
    Err(ReadError::Runs)
}

/// The state the step left the controller in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// Enabled with its admin queues, no I/O queue made, no command
    /// outstanding: the namespace was refused, or the I/O queues' frames or
    /// sizes were.
    Admin,
    /// Enabled with its admin queues and I/O queue pair 1, no command
    /// outstanding.
    Io,
    /// Reset again and its bus mastering turned off, after a command
    /// failed.
    Disabled {
        reset: Result<Reset, ResetError>,
        master: Result<Mastering, ConfigError>,
    },
}

/// What the step came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub at: Location,
    pub namespace: Result<Namespace, NamespaceError>,
    /// The I/O queues, if the namespace was taken.
    pub queues: Option<Result<IoQueues, QueuesError>>,
    /// The table, if the queues were made.
    pub table: Option<Result<Outcome, ReadError>>,
    /// The Read commands that completed.
    pub reads: u32,
    pub left: Left,
    /// The frames the controller was given, kept for good: the admin
    /// queues' three, and the I/O queues' three once taken.
    pub kept: u64,
    /// The frames in use after the step.
    pub in_use: u64,
}

/// The frames the admin queues and their buffer took.
pub const ADMIN_FRAMES: u64 = 3;
/// The frames the I/O queues and their buffer take.
pub const IO_FRAMES: u64 = 3;

/// Takes the step, from the state the bring-up left: the controller
/// enabled with the kernel's admin queues `admin` and their bookkeeping
/// `admin_pair`. [`namespace`]; then the I/O queue pair's bookkeeping
/// (sizes from [`io_sizes`]), its three frames from `take` (submission
/// queue, completion queue, data buffer: only once the namespace is
/// taken, and only before any address of theirs is given), [`make_queues`];
/// then [`read_table`] into `buffer`. A command that fails anywhere means
/// the controller is reset again and its bus mastering turned off (as
/// `nvme::bring_up` does), since it may still hold a command; a refusal of
/// the namespace, or of the frames, leaves it enabled with its admin
/// queues, no command outstanding. Gives what came of it, and the frames
/// and the I/O pair's bookkeeping, which the caller keeps for good once
/// taken, whatever came of the rest.
#[allow(clippy::too_many_arguments)]
pub fn read<M: AdminMemory>(
    controller: &mut impl Controller,
    config: &mut impl found::Config,
    admin: &mut impl AdminMemory,
    admin_pair: &mut Pair,
    take: impl FnOnce() -> Result<M, NoFrames>,
    buffer: &mut [u8; TABLE_BYTES],
    reached: &Reached,
    identity: &Identity,
    clock: &impl Clock,
) -> (Read, Option<(M, Pair)>) {
    let capabilities = reached.values.capabilities;
    let mut read = Read {
        at: reached.at,
        namespace: Err(NamespaceError::NoNamespace),
        queues: None,
        table: None,
        reads: 0,
        left: Left::Admin,
        kept: ADMIN_FRAMES,
        in_use: 0,
    };
    let disable = |controller: &mut _, config: &mut _| Left::Disabled {
        reset: nvme::reset(controller, capabilities, clock),
        master: found::stop_bus_mastering(config),
    };
    read.namespace = namespace(controller, admin, admin_pair, reached, identity, clock);
    let namespace = match read.namespace {
        Ok(namespace) => namespace,
        Err(NamespaceError::Command(..)) => {
            read.left = disable(controller, config);
            return (read, None);
        }
        Err(_) => return (read, None),
    };
    let entries = io_sizes(capabilities);
    let Ok(mut pair) = Pair::new(IO_QUEUE, entries.0, entries.1) else {
        read.queues = Some(Err(QueuesError::Sizes(entries.0, entries.1)));
        return (read, None);
    };
    let mut io = match take() {
        Ok(io) => io,
        Err(error) => {
            read.queues = Some(Err(QueuesError::Frames(error)));
            return (read, None);
        }
    };
    read.kept += IO_FRAMES;
    let made = make_queues(
        controller,
        admin,
        admin_pair,
        &io,
        entries,
        capabilities,
        clock,
    );
    read.queues = Some(made);
    if let Err(error) = made {
        // Sizes refused before anything was sent leave nothing to undo.
        if !matches!(error, QueuesError::Sizes(..)) {
            read.left = disable(controller, config);
        }
        return (read, Some((io, pair)));
    }
    let (table, reads) = read_table(
        controller,
        &mut io,
        &mut pair,
        admin_pair,
        &namespace,
        identity.max_transfer,
        buffer,
        capabilities,
        clock,
    );
    read.reads = reads;
    read.table = Some(table);
    read.left = match table {
        Ok(_) => Left::Io,
        Err(ReadError::Command { .. }) => disable(controller, config),
        // The reader's or the disk's refusals send nothing more: no command
        // is outstanding.
        Err(_) => Left::Io,
    };
    (read, Some((io, pair)))
}

// ---- The lines ----

/// `BISMUTH KERNEL NVME NAMESPACE <ssss:bb:dd.f> id=<n> blocks=<NSZE>
/// capacity=<NCAP> block=<bytes>`, or `BISMUTH KERNEL NVME NAMESPACE
/// ERROR: <ssss:bb:dd.f> ` and why.
pub fn namespace_line(read: &Read) -> Line {
    let namespace = match read.namespace {
        Ok(namespace) => namespace,
        Err(error) => {
            let mut line = Line::new("BISMUTH KERNEL NVME NAMESPACE ERROR: ");
            pci::push_location(&mut line, read.at).push(" ");
            push_namespace_reason(&mut line, error);
            return line;
        }
    };
    let mut line = Line::new("BISMUTH KERNEL NVME NAMESPACE ");
    pci::push_location(&mut line, read.at)
        .push(" id=")
        .push_decimal(namespace.id.into())
        .push(" blocks=")
        .push_decimal(namespace.blocks)
        .push(" capacity=")
        .push_decimal(namespace.capacity)
        .push(" block=")
        .push_decimal(namespace.block_bytes());
    line
}

/// The command's name, for an error line.
fn push_asked(line: &mut Line, asked: Asked) {
    line.push(match asked {
        Asked::List => "the active namespace list",
        Asked::Namespace => "Identify Namespace",
        Asked::QueueCount => "Set Features, Number of Queues",
        Asked::CompletionQueue => "Create I/O Completion Queue",
        Asked::SubmissionQueue => "Create I/O Submission Queue",
    })
    .push(": ");
}

fn push_namespace_reason(line: &mut Line, error: NamespaceError) {
    match error {
        NamespaceError::Version(vs) => {
            line.push("its version, ")
                .push_hex(vs.into())
                .push(", is below 1.1, which has no active namespace list");
        }
        NamespaceError::Command(asked, error) => {
            push_asked(line, asked);
            nvme::push_identify_reason(line, error);
        }
        NamespaceError::NoNamespace => {
            line.push("it lists no active namespace");
        }
        NamespaceError::Beyond { id, namespaces } => {
            line.push("its first active namespace, ")
                .push_decimal(id.into())
                .push(", is past the ")
                .push_decimal(namespaces.into())
                .push(" it says it has");
        }
        NamespaceError::Empty(id) => {
            line.push("namespace ")
                .push_decimal(id.into())
                .push(" has no blocks");
        }
        NamespaceError::Formats(count) => {
            line.push("it lists ").push_decimal(count.into()).push(
                " LBA formats, more than the 16 NVM Express 1.4 allows (Figure 245), so the \
                     format in use may not be the one FLBAS bits 3:0 name",
            );
        }
        NamespaceError::FormatReserved(bits) => {
            line.push("its FLBAS bits 7:5 read ")
                .push_hex(bits.into())
                .push(
                    ", reserved in NVM Express 1.4 (Figure 245), so the format in use may not \
                     be the one bits 3:0 name",
                );
        }
        NamespaceError::BlockFormatReserved(bits) => {
            line.push("its LBA format in use has bits 31:26 at ")
                .push_hex(bits.into())
                .push(", reserved in NVM Express 1.4 (Figure 246)");
        }
        NamespaceError::ProtectionReserved(bits) => {
            line.push("its DPS bits 7:4 read ")
                .push_hex(bits.into())
                .push(", reserved in NVM Express 1.4 (Figure 245)");
        }
        NamespaceError::Format { index, count } => {
            line.push("its format in use, ")
                .push_decimal(index.into())
                .push(", is past the ")
                .push_decimal(count.into())
                .push(" it lists");
        }
        NamespaceError::NoBlockSize => {
            line.push("its format in use gives no block size from 512 bytes to 64 KiB");
        }
        NamespaceError::BlockSize(shift) => {
            line.push("its blocks are ")
                .push_decimal(1u64 << shift)
                .push(" bytes, not 512 or 4096, which the kernel reads");
        }
        NamespaceError::Metadata { bytes, extended } => {
            line.push("its blocks have ")
                .push_decimal(bytes.into())
                .push(if extended {
                    " bytes of metadata at the end of each, which a plain read would take for data"
                } else {
                    " bytes of metadata in a buffer of their own, which the kernel does not give"
                });
        }
        NamespaceError::Protection(kind) => {
            line.push("protection information of type ")
                .push_decimal(kind.into())
                .push(" is enabled, which the kernel does not check");
        }
    }
}

/// `BISMUTH KERNEL NVME IO <ssss:bb:dd.f> granted=<sq>,<cq> sq=<address>
/// cq=<address> data=<address> entries=<sq>,<cq> in-use=<n>` once the I/O
/// queue pair is made, `BISMUTH KERNEL NVME IO ERROR: <ssss:bb:dd.f> ` and
/// why if not, `None` if it was not tried.
pub fn queues_line(read: &Read) -> Option<Line> {
    let queues = match read.queues? {
        Ok(queues) => queues,
        Err(error) => {
            let mut line = Line::new("BISMUTH KERNEL NVME IO ERROR: ");
            pci::push_location(&mut line, read.at).push(" ");
            match error {
                QueuesError::Sizes(submission, completion) => {
                    line.push("its I/O queues' sizes were refused, ")
                        .push_decimal(submission.into())
                        .push(" and ")
                        .push_decimal(completion.into())
                        .push(" entries");
                }
                QueuesError::Frames(error) => push_frames_reason(&mut line, error),
                QueuesError::Command(asked, error) => {
                    push_asked(&mut line, asked);
                    nvme::push_identify_reason(&mut line, error);
                }
            }
            return Some(line);
        }
    };
    let mut line = Line::new("BISMUTH KERNEL NVME IO ");
    pci::push_location(&mut line, read.at)
        .push(" granted=")
        .push_decimal(queues.granted.0.into())
        .push(",")
        .push_decimal(queues.granted.1.into())
        .push(" sq=")
        .push_hex(queues.submission)
        .push(" cq=")
        .push_hex(queues.completion)
        .push(" data=")
        .push_hex(queues.data)
        .push(" entries=")
        .push_decimal(queues.entries.0.into())
        .push(",")
        .push_decimal(queues.entries.1.into())
        .push(" in-use=")
        .push_decimal(read.in_use);
    Some(line)
}

fn push_frames_reason(line: &mut Line, error: NoFrames) {
    match error {
        NoFrames::Free | NoFrames::Sizes => {
            line.push("no free frame for its I/O queues and buffer");
        }
        NoFrames::NotZero(address) => {
            line.push("a frame for its I/O queues did not read back as zero at ")
                .push_hex(address);
        }
        NoFrames::Refused(address) => {
            line.push("a frame for its I/O queues may not be lent at ")
                .push_hex(address);
        }
    }
}

/// The 32 hexadecimal digits of `guid` in its text form, upper case
/// (UEFI 2.10, appendix A, as `bismuth_gpt::Guid` prints it).
fn push_guid(line: &mut Line, guid: gpt::Guid) {
    let (a, b, c, d) = guid.fields();
    push_digits(line, a.into(), 8);
    line.push("-");
    push_digits(line, b.into(), 4);
    line.push("-");
    push_digits(line, c.into(), 4);
    line.push("-");
    for (i, byte) in d.iter().enumerate() {
        if i == 2 {
            line.push("-");
        }
        push_digits(line, (*byte).into(), 2);
    }
}

/// The low `digits` hexadecimal digits of `value`, upper case, with
/// leading zeros.
fn push_digits(line: &mut Line, value: u64, digits: u32) {
    for at in (0..digits).rev() {
        let digit = (value >> (at * 4)) as u8 & 0xF;
        let text = [if digit < 10 {
            b'0' + digit
        } else {
            b'A' + digit - 10
        }];
        line.push(core::str::from_utf8(&text).unwrap_or("?"));
    }
}

/// `c` as a line shows a character of a partition's name, which comes from
/// the disk: itself from a space to a tilde, but the double quote, which
/// the line puts around the name; `?` for anything else.
pub fn printable(c: char) -> char {
    match c {
        '"' => '?',
        ' '..='~' => c,
        _ => '?',
    }
}

/// A word for a refusal of the GPT reader.
fn push_gpt_error(line: &mut Line, error: gpt::Error) {
    let (word, numbers) = match error {
        gpt::Error::BlockSize => ("block-size", None),
        gpt::Error::DiskSize => ("disk-size", None),
        gpt::Error::Length => ("length", None),
        gpt::Error::Finished => ("finished", None),
        gpt::Error::Signature => ("signature", None),
        gpt::Error::Revision => ("revision", None),
        gpt::Error::HeaderSize => ("header-size", None),
        gpt::Error::HeaderChecksum => ("header-checksum", None),
        gpt::Error::Misplaced => ("misplaced", None),
        gpt::Error::Alternate => ("alternate", None),
        gpt::Error::UsableRange => ("usable-range", None),
        gpt::Error::EntrySize => ("entry-size", None),
        gpt::Error::EntryArray => ("entry-array", None),
        gpt::Error::ArrayTooLarge => ("array-too-large", None),
        gpt::Error::EntryChecksum => ("entry-checksum", None),
        gpt::Error::Reversed(at) => ("reversed:", Some((at, None))),
        gpt::Error::Outside(at) => ("outside:", Some((at, None))),
        gpt::Error::Overlap(a, b) => ("overlap:", Some((a, Some(b)))),
        gpt::Error::CopiesDiffer => ("copies-differ", None),
    };
    line.push(word);
    if let Some((a, b)) = numbers {
        line.push_decimal(a.into());
        if let Some(b) = b {
            line.push(",").push_decimal(b.into());
        }
    }
}

/// `ok`, or the word for what was wrong.
fn push_copy(line: &mut Line, state: Result<(), gpt::Error>) {
    match state {
        Ok(()) => line.push("ok"),
        Err(error) => {
            push_gpt_error(line, error);
            line
        }
    };
}

/// The table's line, then a line for each partition, at most
/// [`PARTITION_LINES`] and then one saying how many more, each handed to
/// `emit`; `buffer` holds the used copy's entry array, as the reader left
/// it. Nothing if the table was not read. For a table: `BISMUTH KERNEL GPT
/// <ssss:bb:dd.f> copy=<primary|backup> mbr=<protective|hybrid>
/// disk=<GUID> entries=<n> used=<n> primary=<ok|why> backup=<ok|why>`,
/// with ` alternate=<why>` when the backup where the primary said could not
/// be used; for each partition `BISMUTH KERNEL GPT PARTITION
/// <ssss:bb:dd.f> index=<n> type=<GUID> first=<n> last=<n> name="<name>"`,
/// the name made printable ([`printable`]). For no table, `BISMUTH KERNEL
/// GPT <ssss:bb:dd.f> none: ` and what block 0 holds, or both copies'
/// damage; for a failure, `BISMUTH KERNEL GPT ERROR: <ssss:bb:dd.f> ` and
/// why.
pub fn table_lines(read: &Read, buffer: &[u8], emit: &mut impl FnMut(&Line)) {
    let Some(table) = read.table else {
        return;
    };
    let outcome = match table {
        Ok(outcome) => outcome,
        Err(error) => {
            let mut line = Line::new("BISMUTH KERNEL GPT ERROR: ");
            pci::push_location(&mut line, read.at).push(" ");
            push_read_reason(&mut line, error);
            emit(&line);
            return;
        }
    };
    let mut line = Line::new("BISMUTH KERNEL GPT ");
    pci::push_location(&mut line, read.at);
    let table = match outcome {
        Outcome::Found(table) => table,
        Outcome::NotGpt(mbr) => {
            line.push(" none: ").push(match mbr {
                Mbr::Blank => "block 0 is blank",
                Mbr::Unrecognised => "block 0 has no MBR marker",
                // Not reached: the reader goes on for these.
                Mbr::Legacy { .. } | Mbr::Protective { .. } | Mbr::Hybrid { .. } => {
                    "block 0 holds an MBR with no GPT record"
                }
            });
            emit(&line);
            return;
        }
        Outcome::Damaged {
            primary,
            backup,
            backup_lba,
            ..
        } => {
            line.push(" none: both copies are damaged: primary=");
            push_gpt_error(&mut line, primary);
            line.push(" backup=");
            push_gpt_error(&mut line, backup);
            line.push(" backup-lba=").push_decimal(backup_lba);
            emit(&line);
            return;
        }
    };
    push_table(&mut line, &table, buffer);
    emit(&line);
    let mut shown = 0;
    let mut more = 0u64;
    for partition in table.partitions(buffer) {
        if shown == PARTITION_LINES {
            more += 1;
            continue;
        }
        shown += 1;
        let mut line = Line::new("BISMUTH KERNEL GPT PARTITION ");
        pci::push_location(&mut line, read.at)
            .push(" index=")
            .push_decimal(partition.index.into())
            .push(" type=");
        push_guid(&mut line, partition.type_guid);
        line.push(" first=")
            .push_decimal(partition.first)
            .push(" last=")
            .push_decimal(partition.last)
            .push(" name=\"");
        for c in partition.name.chars() {
            let mut bytes = [0u8; 4];
            line.push(printable(c).encode_utf8(&mut bytes));
        }
        line.push("\"");
        emit(&line);
    }
    if more != 0 {
        let mut line = Line::new("BISMUTH KERNEL GPT PARTITION ");
        pci::push_location(&mut line, read.at)
            .push(" and ")
            .push_decimal(more)
            .push(" more, not printed");
        emit(&line);
    }
}

/// The table's fields, after its location.
fn push_table(line: &mut Line, table: &Table, buffer: &[u8]) {
    let header = table.header;
    let used = table.partitions(buffer).count() as u64;
    line.push(" copy=")
        .push(match table.copy {
            TableCopy::Primary => "primary",
            TableCopy::Backup => "backup",
        })
        .push(" mbr=")
        .push(match table.mbr {
            Mbr::Hybrid { .. } => "hybrid",
            // The reader finds a table only behind a protective or a hybrid
            // MBR.
            _ => "protective",
        })
        .push(" disk=");
    push_guid(line, header.disk_guid());
    line.push(" entries=")
        .push_decimal(header.entry_count().into())
        .push(" used=")
        .push_decimal(used)
        .push(" primary=");
    push_copy(line, table.primary);
    line.push(" backup=");
    push_copy(line, table.backup);
    if let Some((_, error)) = table.alternate {
        line.push(" alternate=");
        push_gpt_error(line, error);
    }
}

fn push_read_reason(line: &mut Line, error: ReadError) {
    match error {
        ReadError::Disk(error) => {
            line.push("the namespace cannot hold a table: ");
            push_gpt_error(line, error);
        }
        ReadError::Transfer(bytes) => {
            line.push("its largest transfer, ")
                .push_decimal(bytes)
                .push(" bytes, holds no whole block");
        }
        ReadError::Outside { first, count } => {
            line.push("the table asks for ")
                .push_decimal(count)
                .push(" blocks from block ")
                .push_decimal(first)
                .push(", past the namespace or more than the 16384 bytes the kernel reads");
        }
        ReadError::Command { first, error } => {
            line.push("reading from block ")
                .push_decimal(first)
                .push(": ");
            nvme::push_identify_reason(line, error);
        }
        ReadError::Give(error) => {
            line.push("the reader refused the blocks it was given: ");
            push_gpt_error(line, error);
        }
        ReadError::Runs => {
            line.push("the reader asked for more than 9 runs of blocks");
        }
    }
}

/// `BISMUTH KERNEL NVME LEFT <ssss:bb:dd.f> reads=<n> kept=<n>; ` and the
/// state left: the last line of the step, with the Read commands that
/// completed and the frames the controller was given, kept for good.
pub fn left_line(read: &Read) -> Line {
    let mut line = Line::new("BISMUTH KERNEL NVME LEFT ");
    pci::push_location(&mut line, read.at)
        .push(" reads=")
        .push_decimal(read.reads.into())
        .push(" kept=")
        .push_decimal(read.kept);
    match read.left {
        Left::Admin => {
            line.push("; left enabled with its admin queues, no I/O queue");
        }
        Left::Io => {
            line.push(
                "; left enabled with its admin queues and I/O queue pair 1, nothing outstanding",
            );
        }
        Left::Disabled { reset, master } => {
            nvme::push_left(&mut line, nvme::Left::Disabled { reset, master });
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use bismuth_pci::{Bar, Width};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::nvme::Values;

    const AT: Location = Location {
        segment: 0,
        bus: 0,
        device: 5,
        function: 0,
    };
    /// QEMU's controller's CAP (`nvme/tests/data/qemu-registers.md`): MQES
    /// 2047, CQR, TO 15, DSTRD 0, the NVM command set, 4 KiB to 64 KiB.
    const QEMU_CAP: u64 = 0x0040_0820_0F01_07FF;
    /// Where the fake's frames are, as physical addresses: the admin pair's
    /// and the I/O pair's queues and buffers, some above 4 GiB.
    const ADDRESSES: [(u64, u64, u64); 2] = [
        (0x0010_9000, 0x0010_A000, 0x0010_B000),
        (0x2_0010_C000, 0x2_0010_D000, 0x1_0010_E000),
    ];

    /// One completion to post, and the data to write before it.
    struct Pending {
        queue: usize,
        /// The poll at which it is posted.
        at: usize,
        entry: [u8; 16],
        data: Option<Vec<u8>>,
    }

    /// The controller: its registers, its two queue pairs' memory, the
    /// disk it serves blocks from, and how it misbehaves.
    struct Fake {
        cap: u64,
        cc: u32,
        fatal: bool,
        version: u32,
        image: Vec<u8>,
        shift: u8,
        active: Vec<u32>,
        namespace: Vec<u8>,
        granted: u32,
        sq: [Vec<[u8; 64]>; 2],
        cq: [Vec<[u8; 16]>; 2],
        /// The controller's own submission head and completion tail, and
        /// the phase tag it posts with.
        head: [usize; 2],
        tail: [usize; 2],
        phase: [bool; 2],
        data: [Box<[u8; 4096]>; 2],
        made_cq: Option<Command>,
        made_sq: Option<Command>,
        pending: Vec<Pending>,
        /// Commands taken that will never complete.
        stuck: usize,
        polls: usize,
        /// Polls from a command's doorbell to its completion.
        late: usize,
        /// The command on this queue with this opcode completes with this
        /// status field (SC and SCT, bits 15:1 of DW3's high half).
        fail: Option<(usize, u8, u16)>,
        /// The command on this queue with this opcode never completes.
        never: Option<(usize, u8)>,
        /// The command on this queue with this opcode completes with
        /// another identifier.
        stray: Option<(usize, u8)>,
        /// Reads write only the first half of their bytes.
        short: bool,
        /// A read from this block gets one byte of it turned over.
        wrong: Option<u64>,
        /// Every command taken, with its queue.
        commands: Vec<(usize, Command)>,
        /// Every register written, in order.
        writes: Vec<(u64, u32)>,
        /// The buffers read by the kernel, by queue.
        data_reads: Vec<usize>,
    }

    /// An Identify Namespace buffer for a namespace of `blocks` blocks of
    /// 2 ^ `shift` bytes: NSZE and NCAP, NLBAF 0 (one format), FLBAS 0,
    /// LBAF0 with no metadata.
    fn namespace_data(blocks: u64, shift: u8) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..8].copy_from_slice(&blocks.to_le_bytes());
        b[8..16].copy_from_slice(&blocks.to_le_bytes());
        b[128..132].copy_from_slice(&[0, 0, shift, 0]);
        b
    }

    fn fake(image: Vec<u8>, shift: u8) -> Rc<RefCell<Fake>> {
        let blocks = image.len() as u64 >> shift;
        Rc::new(RefCell::new(Fake {
            cap: QEMU_CAP,
            cc: 0x0046_0001,
            fatal: false,
            version: 0x0001_0400,
            image,
            shift,
            active: vec![1],
            namespace: namespace_data(blocks, shift),
            granted: 0x003F_003F,
            sq: [vec![[0; 64]; 64], vec![[0; 64]; 64]],
            cq: [vec![[0; 16]; 256], vec![[0; 16]; 256]],
            head: [0; 2],
            tail: [0; 2],
            phase: [true; 2],
            data: [Box::new([0; 4096]), Box::new([0; 4096])],
            made_cq: None,
            made_sq: None,
            pending: Vec::new(),
            stuck: 0,
            polls: 0,
            late: 0,
            fail: None,
            never: None,
            stray: None,
            short: false,
            wrong: None,
            commands: Vec::new(),
            writes: Vec::new(),
            data_reads: Vec::new(),
        }))
    }

    impl Fake {
        /// Takes queue `q`'s commands up to `tail` and works out each one's
        /// completion.
        fn take(&mut self, q: usize, tail: usize) {
            let entries = self.size(q, true);
            while self.head[q] != tail {
                let command = Command::from_bytes(self.sq[q][self.head[q]]);
                self.head[q] = (self.head[q] + 1) % entries;
                self.commands.push((q, command));
                let opcode = command.opcode();
                if self.never == Some((q, opcode)) {
                    self.stuck += 1;
                    continue;
                }
                let (mut status, mut dw0, mut data) = (0u16, 0u32, None);
                let [cdw10, cdw11, cdw12, ..] = command.dwords();
                match (q, opcode) {
                    (0, 0x06) => {
                        let mut out = vec![0u8; 4096];
                        match cdw10 {
                            0x02 => {
                                for (at, id) in self.active.iter().enumerate() {
                                    out[at * 4..at * 4 + 4].copy_from_slice(&id.to_le_bytes());
                                }
                            }
                            0x00 if self.active.contains(&command.namespace()) => {
                                out.copy_from_slice(&self.namespace);
                            }
                            0x00 => {}
                            _ => status = 0x02,
                        }
                        assert_eq!(command.prp1(), ADDRESSES[0].2, "Identify into the buffer");
                        assert_eq!(command.prp2(), 0, "one page, no PRP2");
                        data = Some(out);
                    }
                    (0, 0x09) => dw0 = self.granted,
                    (0, 0x05) => self.made_cq = Some(command),
                    (0, 0x01) if self.made_cq.is_some() => self.made_sq = Some(command),
                    // Completion Queue Invalid (command specific, 00h).
                    (0, 0x01) => status = 0x100,
                    (1, 0x02) => {
                        let start = u64::from(cdw10) | u64::from(cdw11) << 32;
                        let count = u64::from(cdw12 & 0xFFFF) + 1;
                        let block = 1u64 << self.shift;
                        let (from, to) = (start * block, (start + count) * block);
                        assert_eq!(command.prp1(), ADDRESSES[1].2, "a read into the I/O buffer");
                        assert_eq!(command.prp2(), 0, "one page, no PRP2");
                        assert!(to - from <= 4096, "a read of more than a page");
                        if to > self.image.len() as u64 {
                            // LBA Out of Range (generic, 80h).
                            status = 0x80;
                        } else {
                            let mut bytes = self.image[from as usize..to as usize].to_vec();
                            if self.short {
                                bytes.truncate(bytes.len() / 2);
                            }
                            if self.wrong == Some(start) {
                                bytes[7] ^= 0x40;
                            }
                            data = Some(bytes);
                        }
                    }
                    _ => status = 0x01,
                }
                if self.fail.is_some_and(|(fq, fo, _)| (fq, fo) == (q, opcode)) {
                    status = self.fail.unwrap().2;
                    data = None;
                }
                let mut cid = command.command_id();
                if self.stray == Some((q, opcode)) {
                    cid ^= 0x20;
                }
                let mut entry = [0u8; 16];
                entry[0..4].copy_from_slice(&dw0.to_le_bytes());
                entry[8..10].copy_from_slice(&(self.head[q] as u16).to_le_bytes());
                entry[10..12].copy_from_slice(&(q as u16).to_le_bytes());
                entry[12..14].copy_from_slice(&cid.to_le_bytes());
                entry[14..16].copy_from_slice(&(status << 1).to_le_bytes());
                self.pending.push(Pending {
                    queue: q,
                    at: self.polls + self.late,
                    entry,
                    data,
                });
            }
        }

        /// Queue `q`'s submission or completion queue's entries: the admin
        /// queues' 64 and 256, an I/O queue's as created.
        fn size(&self, q: usize, submission: bool) -> usize {
            let made = if submission {
                self.made_sq
            } else {
                self.made_cq
            };
            match (q, made) {
                (0, _) if submission => 64,
                (0, _) => 256,
                (_, Some(command)) => (command.dwords()[0] >> 16) as usize + 1,
                _ => 0,
            }
        }

        /// Posts every completion due by now: its data first, then the
        /// entry with this pass's phase tag.
        fn post(&mut self) {
            let (due, later): (Vec<_>, Vec<_>) =
                self.pending.drain(..).partition(|p| p.at <= self.polls);
            self.pending = later;
            for p in due {
                if let Some(bytes) = p.data {
                    self.data[p.queue][..bytes.len()].copy_from_slice(&bytes);
                }
                let mut entry = p.entry;
                entry[14] |= u8::from(self.phase[p.queue]);
                let q = p.queue;
                self.cq[q][self.tail[q]] = entry;
                self.tail[q] += 1;
                if self.tail[q] == self.size(q, false) {
                    self.tail[q] = 0;
                    self.phase[q] = !self.phase[q];
                }
            }
        }
    }

    /// The register side.
    struct Registers(Rc<RefCell<Fake>>);

    impl Controller for Registers {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            let f = self.0.borrow();
            Ok(match offset {
                0x00 => f.cap as u32,
                0x04 => (f.cap >> 32) as u32,
                0x14 => f.cc,
                0x1C => (f.cc & 1) | u32::from(f.fatal) << 1,
                _ => return Err(DeviceError::Register(offset)),
            })
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            let mut f = self.0.borrow_mut();
            f.writes.push((offset, value));
            match offset {
                0x14 => f.cc = value,
                0x1000 => f.take(0, value as usize),
                0x1008 if f.made_sq.is_some() => f.take(1, value as usize),
                0x1004 | 0x1008 | 0x100C => {}
                _ => return Err(DeviceError::Register(offset)),
            }
            Ok(())
        }
    }

    /// The memory side of one queue pair: 0 the admin pair's, 1 the I/O
    /// pair's.
    struct Side(Rc<RefCell<Fake>>, usize);

    impl Queues for Side {
        fn submission_queue(&self) -> u64 {
            ADDRESSES[self.1].0
        }

        fn completion_queue(&self) -> u64 {
            ADDRESSES[self.1].1
        }

        fn write_submission(&mut self, slot: u16, entry: &[u8; 64]) -> Option<()> {
            *self.0.borrow_mut().sq[self.1].get_mut(usize::from(slot))? = *entry;
            Some(())
        }

        fn read_completion_dword(&mut self, slot: u16, dword: usize) -> u32 {
            let mut f = self.0.borrow_mut();
            // One poll is one read of DW3, which the kernel makes first.
            if dword == 3 {
                f.polls += 1;
                f.post();
            }
            let entry = f.cq[self.1][usize::from(slot)];
            u32::from_le_bytes(entry[dword * 4..dword * 4 + 4].try_into().unwrap())
        }
    }

    impl AdminMemory for Side {
        fn data_buffer(&self) -> u64 {
            ADDRESSES[self.1].2
        }

        unsafe fn data(&self) -> &[u8; 4096] {
            let mut f = self.0.borrow_mut();
            assert!(
                f.pending.is_empty() && f.stuck == 0,
                "a buffer read with a command outstanding"
            );
            f.data_reads.push(self.1);
            // A copy that lives as long as the test: the fake's own buffer is
            // behind its `RefCell`.
            Box::leak(Box::new(*f.data[self.1]))
        }
    }

    /// The function's command register, bus mastering on.
    struct Space {
        command: u16,
        writes: Vec<u32>,
    }

    impl found::Config for Space {
        fn read(&mut self, offset: u64) -> Result<u32, DeviceError> {
            Ok(match offset {
                0x04 => 0x0010_0000 | u32::from(self.command),
                _ => 0,
            })
        }

        fn write(&mut self, offset: u64, value: u32) -> Result<(), DeviceError> {
            assert_eq!(offset, 0x04);
            self.writes.push(value);
            self.command = value as u16;
            Ok(())
        }
    }

    /// A 100 MHz clock that moves `step` ticks every read.
    struct Ticking {
        now: Cell<u64>,
        step: u64,
    }

    impl Clock for Ticking {
        fn rate(&self) -> bismuth_timers::Rate {
            bismuth_timers::Rate::hz(100_000_000).unwrap()
        }

        fn counter(&self) -> crate::timing::Counter {
            crate::timing::Counter::Up64
        }

        fn read(&self) -> u64 {
            self.now.set(self.now.get() + self.step);
            self.now.get()
        }

        fn pause(&self) {}
    }

    fn reached(f: &Fake) -> Reached {
        Reached {
            at: AT,
            bar: Bar::Memory {
                base: 0xC0_0000_0000,
                width: Width::Bits64,
                prefetchable: false,
            },
            size: 0x4000,
            values: Values {
                capabilities: f.cap,
                version: f.version,
                configuration: 0x0046_0001,
                status: 1,
            },
            frames: 0,
            in_use: 9,
        }
    }

    fn identity(namespaces: u32, max_transfer: TransferLimit) -> Identity {
        Identity {
            model: [b' '; 40],
            serial: [b' '; 20],
            firmware: [b' '; 8],
            namespaces,
            max_transfer,
            waited_us: 1,
        }
    }

    /// What a run gave: the step's outcome, its lines, whether the frames
    /// were asked for, the I/O pair if kept, and the function.
    struct Ran {
        read: Read,
        lines: Vec<String>,
        asked: bool,
        io: Option<Pair>,
        space: Space,
    }

    /// Takes the step over `fake`, whose controller says it has
    /// `namespaces` namespaces and transfers at most `limit`, its frames
    /// given (`frames`) or refused.
    fn run_with(
        fake: &Rc<RefCell<Fake>>,
        namespaces: u32,
        limit: TransferLimit,
        frames: bool,
    ) -> Ran {
        let mut admin = Side(Rc::clone(fake), 0);
        let mut admin_pair = Pair::new(0, 64, 256).unwrap();
        let mut space = Space {
            command: 0x0407,
            writes: Vec::new(),
        };
        let mut buffer = Box::new([0u8; TABLE_BYTES]);
        let asked = Cell::new(false);
        let reached = reached(&fake.borrow());
        let clock = Ticking {
            now: Cell::new(1_000),
            step: 100,
        };
        let (mut read, kept) = super::read(
            &mut Registers(Rc::clone(fake)),
            &mut space,
            &mut admin,
            &mut admin_pair,
            || {
                asked.set(true);
                if frames {
                    Ok(Side(Rc::clone(fake), 1))
                } else {
                    Err(NoFrames::Free)
                }
            },
            &mut buffer,
            &reached,
            &identity(namespaces, limit),
            &clock,
        );
        read.in_use = 15;
        let mut lines = vec![namespace_line(&read).as_str().to_string()];
        lines.extend(queues_line(&read).map(|line| line.as_str().to_string()));
        table_lines(&read, &buffer[..], &mut |line| {
            lines.push(line.as_str().to_string())
        });
        lines.push(left_line(&read).as_str().to_string());
        // Nothing outstanding on the admin queues unless a command failed,
        // after which the controller was reset.
        if !matches!(read.left, Left::Disabled { .. }) {
            assert_eq!(admin_pair.outstanding(), 0, "{lines:?}");
        }
        Ran {
            read,
            lines,
            asked: asked.get(),
            io: kept.map(|(_, pair)| pair),
            space,
        }
    }

    fn run(fake: &Rc<RefCell<Fake>>) -> Ran {
        run_with(fake, 1, TransferLimit::Bytes(524_288), true)
    }

    /// The image `sfdisk` made (`gpt/tests/data/sfdisk.md`), rebuilt from
    /// its records: a 64-bit offset, a 32-bit length and that many bytes.
    fn sfdisk(records: &[u8]) -> Vec<u8> {
        let mut image = vec![0u8; 1 << 20];
        let mut at = 0;
        while at < records.len() {
            let offset = u64::from_le_bytes(records[at..at + 8].try_into().unwrap()) as usize;
            let length = u32::from_le_bytes(records[at + 8..at + 12].try_into().unwrap()) as usize;
            image[offset..offset + length].copy_from_slice(&records[at + 12..at + 12 + length]);
            at += 12 + length;
        }
        image
    }

    const LEFT_IO: &str =
        "; left enabled with its admin queues and I/O queue pair 1, nothing outstanding";

    #[test]
    fn the_table_is_read_from_the_disk_and_printed() {
        let fake = self::fake(crate::gpt_image::image(), 9);
        let ran = run(&fake);
        assert_eq!(
            ran.lines,
            [
                "BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=1 blocks=2048 capacity=2048 block=512",
                "BISMUTH KERNEL NVME IO 0000:00:05.0 granted=64,64 sq=0x20010c000 cq=0x20010d000 \
                 data=0x10010e000 entries=64,256 in-use=15",
                "BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective \
                 disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 primary=ok backup=ok",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=0 \
                 type=B15A7001-0001-4000-8000-4249534D5554 first=64 last=575 name=\"bismuth boot\"",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=1 \
                 type=B15A7002-0002-4000-8000-4249534D5554 first=576 last=1535 name=\"bismuth data\"",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=3 \
                 type=B15A7002-0002-4000-8000-4249534D5554 first=1536 last=1983 name=\"?n?code ?3?\"",
                &format!("BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=11 kept=6{LEFT_IO}"),
            ]
        );
        assert_eq!(ran.read.left, Left::Io);
        let f = fake.borrow();
        // The admin commands in order: the active list (Identify, CNS 02h,
        // NSID 0), the namespace (CNS 00h, NSID 1), Number of Queues (FID
        // 07h, one of each, zero-based), the completion queue (QID 1,
        // QSIZE 255, PC, no interrupt) and the submission queue (QID 1,
        // QSIZE 63, PC, CQID 1).
        let admin: Vec<_> = f
            .commands
            .iter()
            .filter(|(q, _)| *q == 0)
            .map(|(_, c)| {
                (
                    c.opcode(),
                    c.namespace(),
                    c.prp1(),
                    c.dwords()[..2].to_vec(),
                )
            })
            .collect();
        assert_eq!(
            admin,
            [
                (0x06, 0, 0x0010_B000, vec![2, 0]),
                (0x06, 1, 0x0010_B000, vec![0, 0]),
                (0x09, 0, 0, vec![7, 0]),
                (0x05, 0, 0x2_0010_D000, vec![0x00FF_0001, 1]),
                (0x01, 0, 0x2_0010_C000, vec![0x003F_0001, 0x0001_0001]),
            ]
        );
        // The reads: block 0, the primary header, the backup header, the
        // backup's array and the primary's, each in reads of 8 blocks, one
        // 4 KiB page; NSID 1, PRP2 0.
        let reads: Vec<_> = f
            .commands
            .iter()
            .filter(|(q, _)| *q == 1)
            .map(|(_, c)| {
                let [cdw10, cdw11, cdw12, ..] = c.dwords();
                assert_eq!((c.opcode(), c.namespace(), c.prp2()), (0x02, 1, 0));
                (u64::from(cdw10) | u64::from(cdw11) << 32, cdw12 + 1)
            })
            .collect();
        assert_eq!(
            reads,
            [
                (0, 1),
                (1, 1),
                (2047, 1),
                (2015, 8),
                (2023, 8),
                (2031, 8),
                (2039, 8),
                (2, 8),
                (10, 8),
                (18, 8),
                (26, 8),
            ]
        );
        // Each queue's doorbells: the tail rung and the head given back for
        // every command, the I/O pair's at 1008h and 100Ch (DSTRD 0).
        let rung = |at| f.writes.iter().filter(|(o, _)| *o == at).count();
        assert_eq!((rung(0x1000), rung(0x1004)), (5, 5));
        assert_eq!((rung(0x1008), rung(0x100C)), (11, 11));
        assert!(!f.writes.iter().any(|(o, _)| *o == 0x14), "CC not written");
        // The admin buffer read twice, the I/O buffer once a read.
        assert_eq!(
            f.data_reads.iter().filter(|q| **q == 0).count(),
            2,
            "{:?}",
            f.data_reads
        );
        assert_eq!(f.data_reads.iter().filter(|q| **q == 1).count(), 11);
        let io = ran.io.expect("kept");
        assert_eq!((io.id(), io.tail(), io.completion_slot()), (1, 11, 11));
        assert!(ran.space.writes.is_empty(), "bus mastering left on");
    }

    #[test]
    fn tables_sfdisk_made_are_read_on_512_and_4096_byte_blocks() {
        let fake = self::fake(
            sfdisk(include_bytes!("../../gpt/tests/data/sfdisk-512.bin")),
            9,
        );
        let ran = run(&fake);
        assert_eq!(
            ran.lines[2..],
            [
                "BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective \
                 disk=5B1D3E7A-9C2F-4E61-8A0B-1C2D3E4F5061 entries=128 used=3 primary=ok backup=ok",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=0 \
                 type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B first=34 last=289 name=\"EFI system\"",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=1 \
                 type=0FC63DAF-8483-4772-8E79-3D69D8477DE4 first=290 last=1313 name=\"Bismuth data\"",
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=2 \
                 type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7 first=1400 last=1999 name=\"?n?code ?\"",
                &format!("BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=11 kept=6{LEFT_IO}"),
            ]
        );
        let fake = self::fake(
            sfdisk(include_bytes!("../../gpt/tests/data/sfdisk-4096.bin")),
            12,
        );
        let ran = run(&fake);
        assert_eq!(
            ran.lines[0],
            "BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=1 blocks=256 capacity=256 block=4096"
        );
        assert!(
            ran.lines[2].contains(" disk=6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172 entries=128 used=2 ")
        );
        assert!(ran.lines[4].ends_with(" first=70 last=219 name=\"Bismuth data\""));
        // A block a read: block 0, the headers, and four of each array.
        assert!(ran.lines[5].contains(" reads=11 "));
        let f = fake.borrow();
        assert!(
            f.commands
                .iter()
                .filter(|(q, _)| *q == 1)
                .all(|(_, c)| c.dwords()[2] == 0),
            "one block, NLB 0"
        );
    }

    #[test]
    fn late_completions_are_waited_for_against_the_clock() {
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().late = 300;
        let ran = run(&fake);
        assert_eq!(ran.read.left, Left::Io);
        assert!(ran.lines[2].contains(" copy=primary "));
        // 16 commands, each polled for 300 times before it came.
        assert!(fake.borrow().polls >= 16 * 300);
    }

    #[test]
    fn a_read_that_never_completes_times_out_and_the_controller_is_reset() {
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().never = Some((1, 0x02));
        let ran = run(&fake);
        let last = ran.lines.last().unwrap();
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT ERROR: 0000:00:05.0 reading from block 0: no completion within \
             7500 ms: csts=0x1"
        );
        assert!(
            last.starts_with(
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=6; reset again in "
            ),
            "{last}"
        );
        assert!(
            last.ends_with("us, bus mastering turned off: command=0x403"),
            "{last}"
        );
        // CC written with EN cleared, and bus mastering off.
        let f = fake.borrow();
        assert!(f.writes.contains(&(0x14, 0x0046_0000)));
        assert_eq!(ran.space.writes, [0x0403]);
        // The buffer the read named was never read: the fake would have
        // refused it.
        assert!(!f.data_reads.contains(&1));
        assert!(ran.io.is_some(), "the I/O frames kept");
    }

    #[test]
    fn a_read_completed_with_an_error_or_for_another_command_fails_and_resets() {
        for (fail, stray, words) in [
            (
                Some((1, 0x02, 0x80)),
                None,
                "completed with an error: sct=0x0 sc=0x80 dnr=0 m=0",
            ),
            (
                None,
                Some((1, 0x02)),
                "a completion for a command not sent: sqid=0x1 cid=0x20 sqhd=0x1",
            ),
        ] {
            let fake = self::fake(crate::gpt_image::image(), 9);
            fake.borrow_mut().fail = fail;
            fake.borrow_mut().stray = stray;
            let ran = run(&fake);
            assert_eq!(
                ran.lines[2],
                format!("BISMUTH KERNEL GPT ERROR: 0000:00:05.0 reading from block 0: {words}")
            );
            assert!(matches!(
                ran.read.left,
                Left::Disabled {
                    reset: Ok(_),
                    master: Ok(_)
                }
            ));
            assert!(!fake.borrow().data_reads.contains(&1));
        }
    }

    #[test]
    fn short_or_wrong_data_is_damage_the_reader_reports() {
        // Half of block 0 written, the half of zeros before the protective
        // record: the rest of the buffer, zeroed when it was lent, stays
        // zero, so block 0 reads as blank, not as the table.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().short = true;
        let ran = run(&fake);
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 none: block 0 is blank"
        );
        assert_eq!(ran.read.left, Left::Io);
        // A byte of the primary's array turned over: its checksum fails, and
        // the backup is used.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().wrong = Some(2);
        let ran = run(&fake);
        assert!(
            ran.lines[2].ends_with(" primary=entry-checksum backup=ok"),
            "{}",
            ran.lines[2]
        );
        assert!(ran.lines[2].contains(" copy=backup "));
        assert_eq!(ran.lines.len(), 7);
        // Both headers' checksums wrong: no valid table.
        let mut image = crate::gpt_image::image_with_bad_primary();
        image[(2047 * 512) + 16] ^= 1;
        let ran = run(&fake_with(image));
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 none: both copies are damaged: \
             primary=header-checksum backup=header-checksum backup-lba=2047"
        );
        assert_eq!(ran.lines.len(), 4);
        // A blank disk.
        let ran = run(&fake_with(vec![0; 1 << 20]));
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 none: block 0 is blank"
        );
        assert!(ran.lines[3].contains(" reads=1 "));
    }

    fn fake_with(image: Vec<u8>) -> Rc<RefCell<Fake>> {
        fake(image, 9)
    }

    #[test]
    fn a_namespace_a_plain_read_would_get_wrong_is_refused() {
        let start = "BISMUTH KERNEL NVME NAMESPACE ERROR: 0000:00:05.0 ";
        type Change = fn(&mut Fake);
        let cases: [(Change, &str); 10] = [
            (
                |f| f.namespace[130] = 10,
                "its blocks are 1024 bytes, not 512 or 4096, which the kernel reads",
            ),
            (
                |f| f.namespace[130] = 0,
                "its format in use gives no block size from 512 bytes to 64 KiB",
            ),
            (
                |f| {
                    f.namespace[128] = 8;
                    f.namespace[26] = 0x10;
                },
                "its blocks have 8 bytes of metadata at the end of each, which a plain read \
                 would take for data",
            ),
            (
                |f| f.namespace[128] = 16,
                "its blocks have 16 bytes of metadata in a buffer of their own, which the kernel \
                 does not give",
            ),
            (
                |f| f.namespace[29] = 0x09,
                "protection information of type 1 is enabled, which the kernel does not check",
            ),
            (
                |f| f.namespace[26] = 1,
                "its format in use, 1, is past the 1 it lists",
            ),
            (|f| f.namespace[..8].fill(0), "namespace 1 has no blocks"),
            (|f| f.active.clear(), "it lists no active namespace"),
            (
                |f| f.active = vec![2],
                "its first active namespace, 2, is past the 1 it says it has",
            ),
            (
                |f| f.version = 0x0001_0000,
                "its version, 0x10000, is below 1.1, which has no active namespace list",
            ),
        ];
        for (change, words) in cases {
            let fake = self::fake(crate::gpt_image::image(), 9);
            change(&mut fake.borrow_mut());
            let ran = run(&fake);
            assert_eq!(ran.lines[0], format!("{start}{words}"));
            assert_eq!(
                ran.lines[1],
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=3; left enabled with its \
                 admin queues, no I/O queue"
            );
            assert_eq!(ran.lines.len(), 2);
            assert_eq!(ran.read.left, Left::Admin);
            // No frame asked for, nothing reset, no I/O command.
            assert!(!ran.asked);
            let f = fake.borrow();
            assert!(!f.writes.iter().any(|(at, _)| *at == 0x14 || *at >= 0x1008));
            assert!(ran.space.writes.is_empty());
        }
        // A format past NLBAF is refused even when its entry reads well.
        let fake = self::fake(crate::gpt_image::image(), 9);
        {
            let mut f = fake.borrow_mut();
            f.namespace[25] = 1;
            f.namespace[26] = 1;
            f.namespace[132..136].copy_from_slice(&[0, 0, 9, 0]);
        }
        assert!(run(&fake).lines[0].starts_with("BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 "));
    }

    #[test]
    fn a_failed_admin_command_resets_the_controller_and_keeps_what_it_was_given() {
        for (q, opcode, frames, words) in [
            (
                0,
                0x06,
                false,
                "BISMUTH KERNEL NVME NAMESPACE ERROR: 0000:00:05.0 the active namespace list: ",
            ),
            (
                0,
                0x09,
                true,
                "BISMUTH KERNEL NVME IO ERROR: 0000:00:05.0 Set Features, Number of Queues: ",
            ),
            (
                0,
                0x05,
                true,
                "BISMUTH KERNEL NVME IO ERROR: 0000:00:05.0 Create I/O Completion Queue: ",
            ),
            (
                0,
                0x01,
                true,
                "BISMUTH KERNEL NVME IO ERROR: 0000:00:05.0 Create I/O Submission Queue: ",
            ),
        ] {
            let fake = self::fake(crate::gpt_image::image(), 9);
            fake.borrow_mut().fail = Some((q, opcode, 0x02));
            let ran = run(&fake);
            let line = ran
                .lines
                .iter()
                .find(|line| line.contains(" ERROR: "))
                .unwrap();
            assert_eq!(
                *line,
                format!("{words}completed with an error: sct=0x0 sc=0x2 dnr=0 m=0")
            );
            assert!(matches!(
                ran.read.left,
                Left::Disabled {
                    reset: Ok(_),
                    master: Ok(_)
                }
            ));
            assert_eq!(ran.asked, frames);
            assert_eq!(ran.io.is_some(), frames, "the I/O frames kept once taken");
            let kept = if frames { "kept=6" } else { "kept=3" };
            assert!(ran.lines.last().unwrap().contains(kept));
            assert_eq!(ran.space.writes, [0x0403]);
        }
        // A namespace's Identify that never completes.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().never = Some((0, 0x06));
        let ran = run(&fake);
        assert!(ran.lines[0].ends_with(": no completion within 7500 ms: csts=0x1"));
        assert!(matches!(ran.read.left, Left::Disabled { .. }));
    }

    #[test]
    fn frames_that_cannot_be_had_leave_it_enabled_with_its_admin_queues() {
        let fake = self::fake(crate::gpt_image::image(), 9);
        let ran = run_with(&fake, 1, TransferLimit::None, false);
        assert_eq!(
            ran.lines[1..],
            [
                "BISMUTH KERNEL NVME IO ERROR: 0000:00:05.0 no free frame for its I/O queues and \
                 buffer",
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=3; left enabled with its \
                 admin queues, no I/O queue",
            ]
        );
        assert!(ran.asked && ran.io.is_none());
        // Nothing sent past the namespace's two Identify commands.
        assert_eq!(fake.borrow().commands.len(), 2);
    }

    #[test]
    fn the_queues_are_as_large_as_a_frame_or_mqes_allows() {
        assert_eq!(io_sizes(QEMU_CAP), (64, 256));
        // MQES 3: four entries each.
        assert_eq!(io_sizes(QEMU_CAP & !0xFFFF | 3), (4, 4));
        assert_eq!(io_sizes(QEMU_CAP & !0xFFFF | 100), (64, 101));
        assert_eq!(io_sizes(QEMU_CAP & !0xFFFF | 255), (64, 256));
        assert_eq!(io_sizes(QEMU_CAP | 0xFFFF), (64, 256));
        // A controller allowing four entries gets four, and its commands
        // still go round the queue.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().cap = QEMU_CAP & !0xFFFF | 3;
        let ran = run(&fake);
        assert!(ran.lines[1].contains(" entries=4,4 "), "{}", ran.lines[1]);
        assert!(ran.lines[2].contains(" copy=primary "));
        let f = fake.borrow();
        let create = |opcode| {
            f.commands
                .iter()
                .find(|(q, c)| *q == 0 && c.opcode() == opcode)
                .unwrap()
                .1
                .dwords()[0]
        };
        assert_eq!((create(0x05), create(0x01)), (0x0003_0001, 0x0003_0001));
        assert_eq!(ran.io.unwrap().tail(), 11 % 4);
    }

    #[test]
    fn a_largest_transfer_below_a_page_makes_reads_smaller() {
        assert_eq!(blocks_per_read(9, TransferLimit::Bytes(524_288)), 8);
        assert_eq!(blocks_per_read(9, TransferLimit::Bytes(4096)), 8);
        assert_eq!(blocks_per_read(9, TransferLimit::Bytes(1024)), 2);
        assert_eq!(blocks_per_read(9, TransferLimit::Bytes(511)), 0);
        assert_eq!(blocks_per_read(12, TransferLimit::Bytes(4096)), 1);
        assert_eq!(blocks_per_read(12, TransferLimit::Bytes(2048)), 0);
        assert_eq!(blocks_per_read(9, TransferLimit::None), 8);
        assert_eq!(blocks_per_read(12, TransferLimit::PowerOfTwo(70)), 1);
        let fake = self::fake(crate::gpt_image::image(), 9);
        let ran = run_with(&fake, 1, TransferLimit::Bytes(1024), true);
        // Each array in sixteen reads of two blocks.
        assert!(ran.lines.last().unwrap().contains(" reads=35 "));
        assert!(
            fake.borrow()
                .commands
                .iter()
                .filter(|(q, _)| *q == 1)
                .all(|(_, c)| c.dwords()[2] <= 1)
        );
        let fake = fake_with(crate::gpt_image::image());
        let ran = run_with(&fake, 1, TransferLimit::Bytes(256), true);
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT ERROR: 0000:00:05.0 its largest transfer, 256 bytes, holds no \
             whole block"
        );
        assert_eq!(ran.read.left, Left::Io);
    }

    #[test]
    fn a_namespace_too_small_for_a_table_or_its_table_is_said_so() {
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().namespace[..8].copy_from_slice(&2u64.to_le_bytes());
        let ran = run(&fake);
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT ERROR: 0000:00:05.0 the namespace cannot hold a table: disk-size"
        );
        // A namespace smaller than the disk the table was written for: the
        // primary's other copy is past its end, and the last block holds no
        // header.
        let fake = fake_with(crate::gpt_image::image());
        fake.borrow_mut().namespace[..8].copy_from_slice(&1000u64.to_le_bytes());
        let ran = run(&fake);
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 none: both copies are damaged: primary=alternate \
             backup=signature backup-lba=999"
        );
        // Nothing past the namespace was asked for.
        assert!(
            fake.borrow()
                .commands
                .iter()
                .filter(|(q, _)| *q == 1)
                .all(|(_, c)| c.dwords()[0] < 1000)
        );
    }

    #[test]
    fn past_sixteen_partitions_one_line_says_how_many_more() {
        // Twenty partitions of one block each, from block 34, written
        // into the image's two arrays with their checksums.
        let mut image = crate::gpt_image::image();
        let mut array = vec![0u8; 16384];
        for i in 0..20usize {
            let entry = &mut array[i * 128..i * 128 + 128];
            entry[0] = 0xAA;
            entry[32..40].copy_from_slice(&(34 + i as u64).to_le_bytes());
            entry[40..48].copy_from_slice(&(34 + i as u64).to_le_bytes());
            entry[56] = b'a' + i as u8;
        }
        let crc = crate::gpt_image::crc32(&array);
        for (header, entries) in [(1usize, 2usize), (2047, 2015)] {
            image[entries * 512..entries * 512 + 16384].copy_from_slice(&array);
            let h = &mut image[header * 512..header * 512 + 92];
            h[88..92].copy_from_slice(&crc.to_le_bytes());
            h[16..20].fill(0);
            let sum = crate::gpt_image::crc32(h);
            h[16..20].copy_from_slice(&sum.to_le_bytes());
        }
        let ran = run(&fake_with(image));
        assert!(
            ran.lines[2].contains(" used=20 primary=ok backup=ok"),
            "{}",
            ran.lines[2]
        );
        assert_eq!(ran.lines.len(), 3 + 16 + 2);
        assert!(ran.lines[18].ends_with(
            " index=15 type=000000AA-0000-0000-0000-000000000000 first=49 last=49 name=\"p\""
        ));
        assert_eq!(
            ran.lines[19],
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 and 4 more, not printed"
        );
    }

    #[test]
    fn a_name_from_the_disk_is_shown_printable() {
        for (c, shown) in [
            ('a', 'a'),
            (' ', ' '),
            ('~', '~'),
            ('"', '?'),
            ('\u{7f}', '?'),
            ('\u{1f}', '?'),
            ('\0', '?'),
            ('\u{e9}', '?'),
            ('\u{fffd}', '?'),
        ] {
            assert_eq!(printable(c), shown, "{c:?}");
        }
    }

    #[test]
    fn the_longest_lines_fit() {
        let widest = Location {
            segment: 0xFFFF,
            bus: 0xFF,
            device: 0x1F,
            function: 7,
        };
        let guid = gpt::Guid::from_bytes([0xFF; 16]);
        let mut read = Read {
            at: widest,
            namespace: Ok(Namespace {
                id: u32::MAX,
                blocks: u64::MAX,
                capacity: u64::MAX,
                block_shift: 12,
            }),
            queues: Some(Ok(IoQueues {
                granted: (65_536, 65_536),
                submission: u64::MAX,
                completion: u64::MAX,
                data: u64::MAX,
                entries: (65_536, 65_536),
            })),
            table: None,
            reads: u32::MAX,
            left: Left::Disabled {
                reset: Err(ResetError::StillReady {
                    csts: u32::MAX,
                    limit_ms: u64::MAX,
                    wrote: true,
                }),
                master: Err(ConfigError::StillMastering(0xFFFF)),
            },
            kept: u64::MAX,
            in_use: u64::MAX,
        };
        let mut lengths = vec![
            namespace_line(&read).as_str().len(),
            queues_line(&read).unwrap().as_str().len(),
            left_line(&read).as_str().len(),
        ];
        for error in [
            NamespaceError::Metadata {
                bytes: u16::MAX,
                extended: true,
            },
            NamespaceError::Beyond {
                id: u32::MAX,
                namespaces: u32::MAX,
            },
            NamespaceError::Command(
                Asked::List,
                IdentifyError::Stray {
                    why: bismuth_nvme::queue::Stray::Head(0xFFFF),
                    queue: 0xFFFF,
                    command: 0xFFFF,
                    head: 0xFFFF,
                },
            ),
        ] {
            read.namespace = Err(error);
            lengths.push(namespace_line(&read).as_str().len());
        }
        let mut emitted = Vec::new();
        for table in [
            Err(ReadError::Command {
                first: u64::MAX,
                error: IdentifyError::Timeout {
                    csts: u32::MAX,
                    limit_ms: u64::MAX,
                },
            }),
            Err(ReadError::Outside {
                first: u64::MAX,
                count: u64::MAX,
            }),
            Ok(Outcome::Damaged {
                mbr: Mbr::Blank,
                primary: gpt::Error::Overlap(u32::MAX, u32::MAX),
                backup: gpt::Error::Overlap(u32::MAX, u32::MAX),
                backup_lba: u64::MAX,
                alternate: None,
            }),
        ] {
            read.table = Some(table);
            table_lines(&read, &[], &mut |line| emitted.push(line.as_str().len()));
        }
        // A partition line at its widest: every field at its largest, a
        // name of 36 characters.
        let mut entry = [0xFFu8; 128];
        entry[56..128].copy_from_slice(&[b'W', 0].repeat(36));
        let mut line = Line::new("BISMUTH KERNEL GPT PARTITION ");
        pci::push_location(&mut line, widest).push(" index=4294967295 type=");
        push_guid(&mut line, guid);
        line.push(" first=18446744073709551615 last=18446744073709551615 name=\"");
        line.push(&"W".repeat(36)).push("\"");
        lengths.push(line.as_str().len());
        // A table line at its widest: the longest words for both copies and
        // the alternate.
        let mut line = Line::new("BISMUTH KERNEL GPT ");
        pci::push_location(&mut line, widest).push(" copy=primary mbr=protective disk=");
        push_guid(&mut line, guid);
        line.push(" entries=4294967295 used=4294967295 primary=");
        push_gpt_error(&mut line, gpt::Error::Overlap(u32::MAX, u32::MAX));
        line.push(" backup=");
        push_gpt_error(&mut line, gpt::Error::Overlap(u32::MAX, u32::MAX));
        line.push(" alternate=");
        push_gpt_error(&mut line, gpt::Error::Overlap(u32::MAX, u32::MAX));
        lengths.push(line.as_str().len());
        lengths.extend(emitted);
        for length in lengths {
            assert!(length < Line::CAPACITY, "{length}");
        }
    }

    /// A GPT header of 92 bytes (UEFI 2.10, 5.3.2, as the `bismuth-gpt`
    /// reader checks it) in block `at`, the other copy's in `other`, its
    /// usable range, its `count` entries of 128 bytes from `entries`, and
    /// the array's checksum, with its own checksum worked out.
    #[allow(clippy::too_many_arguments)]
    fn header(
        at: u64,
        other: u64,
        usable: (u64, u64),
        entries: u64,
        count: u32,
        array_crc: u32,
    ) -> [u8; 92] {
        let mut h = [0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&at.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        h[40..48].copy_from_slice(&usable.0.to_le_bytes());
        h[48..56].copy_from_slice(&usable.1.to_le_bytes());
        h[56..72].copy_from_slice(&crate::gpt_image::DISK.bytes());
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&count.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&array_crc.to_le_bytes());
        let crc = crate::gpt_image::crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    }

    /// An entry array of `count` entries, two partitions in it.
    fn entries(count: usize) -> Vec<u8> {
        let mut array = vec![0u8; count * 128];
        for (i, (first, last)) in [(40u64, 99u64), (100, 199)].iter().enumerate() {
            let entry = &mut array[i * 128..i * 128 + 128];
            entry[0] = 0xEE;
            entry[32..40].copy_from_slice(&first.to_le_bytes());
            entry[40..48].copy_from_slice(&last.to_le_bytes());
            entry[56] = b'p';
        }
        array
    }

    /// `image` with `bytes` written from block `block`.
    fn put(image: &mut [u8], block: u64, bytes: &[u8]) {
        let at = block as usize * 512;
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }

    #[test]
    fn the_longest_reading_the_reader_asks_for_is_read_whole() {
        // Eight runs, the most the reader asks for: a sound primary header
        // whose other copy, at block 2017, has a damaged array; the last
        // block's sound backup; the primary's damaged array; then the last
        // block's array again. Arrays of 64 entries, 16 blocks, two reads
        // each.
        let good = entries(64);
        let crc = crate::gpt_image::crc32(&good);
        let mut bad = good.clone();
        bad[40] ^= 1;
        let usable = (40, 2000);
        let mut image = crate::gpt_image::image();
        image[512..].fill(0);
        put(&mut image, 1, &header(1, 2017, usable, 2, 64, crc));
        put(&mut image, 2, &bad);
        put(&mut image, 2017, &header(2017, 1, usable, 2001, 64, crc));
        put(&mut image, 2001, &bad);
        put(&mut image, 2047, &header(2047, 1, usable, 2031, 64, crc));
        put(&mut image, 2031, &good);
        let fake = fake_with(image);
        let ran = run(&fake);
        assert_eq!(
            ran.lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 copy=backup mbr=protective \
             disk=B15A0001-2026-4E93-9A51-001122334455 entries=64 used=2 \
             primary=entry-checksum backup=ok alternate=entry-checksum"
        );
        assert_eq!(ran.lines.len(), 6);
        assert!(ran.lines[5].contains(" reads=12 "), "{}", ran.lines[5]);
        let starts: Vec<u64> = fake
            .borrow()
            .commands
            .iter()
            .filter(|(q, _)| *q == 1)
            .map(|(_, c)| u64::from(c.dwords()[0]))
            .collect();
        assert_eq!(
            starts,
            [0, 1, 2017, 2001, 2009, 2047, 2031, 2039, 2, 10, 2031, 2039]
        );
    }

    #[test]
    fn a_run_that_is_not_whole_pages_ends_with_a_shorter_read() {
        // Arrays of 100 entries, 25 blocks: three reads of 8 and one of 1,
        // the backup's last one in the disk's second last block.
        let array = entries(100);
        let crc = crate::gpt_image::crc32(&array);
        let usable = (40, 2000);
        let mut image = crate::gpt_image::image();
        image[512..].fill(0);
        put(&mut image, 1, &header(1, 2047, usable, 2, 100, crc));
        put(&mut image, 2, &array);
        put(&mut image, 2047, &header(2047, 1, usable, 2022, 100, crc));
        put(&mut image, 2022, &array);
        let fake = fake_with(image);
        let ran = run(&fake);
        assert!(ran.lines[2].ends_with(" entries=100 used=2 primary=ok backup=ok"));
        let reads: Vec<(u64, u32)> = fake
            .borrow()
            .commands
            .iter()
            .filter(|(q, _)| *q == 1)
            .map(|(_, c)| (u64::from(c.dwords()[0]), c.dwords()[2] + 1))
            .collect();
        assert_eq!(
            reads,
            [
                (0, 1),
                (1, 1),
                (2047, 1),
                (2022, 8),
                (2030, 8),
                (2038, 8),
                (2046, 1),
                (2, 8),
                (10, 8),
                (18, 8),
                (26, 1),
            ]
        );
    }

    #[test]
    fn a_completion_that_leaves_another_command_outstanding_is_refused() {
        // A command the pair counts as outstanding that the controller
        // never saw: the next one completes, and the pair still holds one,
        // so its buffer could still be written and `send` refuses.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().head[0] = 1;
        let mut pair = Pair::new(0, 64, 256).unwrap();
        pair.submit(Command::new(0x06)).unwrap();
        let clock = Ticking {
            now: Cell::new(1_000),
            step: 100,
        };
        let count = Admin::SetNumberOfQueues {
            submission: QueueCount::new(1).unwrap(),
            completion: QueueCount::new(1).unwrap(),
        }
        .encode();
        let sent = send(
            &mut Registers(Rc::clone(&fake)),
            &mut Side(Rc::clone(&fake), 0),
            &mut pair,
            count,
            QEMU_CAP,
            &clock,
        );
        assert_eq!(sent, Err(IdentifyError::Outstanding(1)));
        // And a read with a command outstanding on the admin pair is not
        // copied: the admin buffer could be written at any time.
        let fake = self::fake(crate::gpt_image::image(), 9);
        {
            let mut f = fake.borrow_mut();
            f.made_cq = Some(Command::from_bytes([0; 64]));
            let mut sq = Command::new(0x01);
            sq.set_dwords([0x003F_0001, 0x0001_0001, 0, 0, 0, 0]);
            f.made_sq = Some(sq);
            f.made_cq = Some(sq);
        }
        let mut io = Pair::new(1, 64, 64).unwrap();
        let mut buffer = Box::new([0u8; TABLE_BYTES]);
        let namespace = Namespace {
            id: 1,
            blocks: 2048,
            capacity: 2048,
            block_shift: 9,
        };
        let (table, reads) = read_table(
            &mut Registers(Rc::clone(&fake)),
            &mut Side(Rc::clone(&fake), 1),
            &mut io,
            &pair,
            &namespace,
            TransferLimit::None,
            &mut buffer,
            QEMU_CAP,
            &clock,
        );
        assert_eq!(
            table,
            Err(ReadError::Command {
                first: 0,
                error: IdentifyError::Outstanding(1)
            })
        );
        assert_eq!(reads, 0);
        assert!(!fake.borrow().data_reads.contains(&1));
    }

    #[test]
    fn the_wait_for_a_completion_ends_at_cap_to_to_the_tick() {
        // CAP.TO 15, 7.5 s; 7.5 us a read of the clock: 1,000,000 turns,
        // each one poll of the completion slot, then the wait ends, on the
        // turn whose reading reaches the bound.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().never = Some((0, 0x06));
        let mut pair = Pair::new(0, 64, 256).unwrap();
        let clock = Ticking {
            now: Cell::new(1_000),
            step: 750,
        };
        let list = Admin::Identify {
            target: Identify::ActiveNamespaces { after: 0 },
            data: DataPointer {
                prp1: ADDRESSES[0].2,
                prp2: 0,
            },
        }
        .encode();
        let sent = send(
            &mut Registers(Rc::clone(&fake)),
            &mut Side(Rc::clone(&fake), 0),
            &mut pair,
            list,
            QEMU_CAP,
            &clock,
        );
        assert_eq!(
            sent,
            Err(IdentifyError::Timeout {
                csts: 1,
                limit_ms: 7500
            })
        );
        assert_eq!(fake.borrow().polls, 1_000_000);
    }

    #[test]
    fn the_namespace_identifiers_and_versions_at_the_edges() {
        // Version 1.1 has the list.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().version = 0x0001_0100;
        assert!(
            run(&fake).lines[0].starts_with("BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=1 ")
        );
        // FFFFFFFDh is a namespace; FFFFFFFEh and FFFFFFFFh are not, whatever
        // NN says.
        for (id, taken) in [
            (0xFFFF_FFFD, true),
            (0xFFFF_FFFE, false),
            (0xFFFF_FFFF, false),
        ] {
            let fake = self::fake(crate::gpt_image::image(), 9);
            fake.borrow_mut().active = vec![id];
            let ran = run_with(&fake, u32::MAX, TransferLimit::None, true);
            assert_eq!(
                ran.lines[0].starts_with("BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id="),
                taken,
                "{}",
                ran.lines[0]
            );
        }
    }

    #[test]
    fn fields_reserved_in_nvm_express_1_4_are_refused_before_any_read() {
        let start = "BISMUTH KERNEL NVME NAMESPACE ERROR: 0000:00:05.0 ";
        type Change = fn(&mut Fake);
        let cases: [(Change, &str); 11] = [
            // The verifier's case: a 2.0 controller with 18 formats whose
            // FLBAS names format 17 by bits 6:5 and 3:0 (a later revision's
            // reading, not 1.4's): format 1 is plain 512-byte blocks, format
            // 17, at 196, 4096-byte blocks with 8 bytes of metadata.
            (
                |f| {
                    f.version = 0x0002_0000;
                    f.namespace[25] = 17;
                    f.namespace[26] = 0x21;
                    f.namespace[132..136].copy_from_slice(&[0, 0, 9, 0]);
                    f.namespace[196..200].copy_from_slice(&[8, 0, 12, 0]);
                },
                "it lists 18 LBA formats, more than the 16 NVM Express 1.4 allows (Figure 245), \
                 so the format in use may not be the one FLBAS bits 3:0 name",
            ),
            (
                |f| f.namespace[25] = 16,
                "it lists 17 LBA formats, more than the 16 NVM Express 1.4 allows (Figure 245), \
                 so the format in use may not be the one FLBAS bits 3:0 name",
            ),
            (
                |f| f.namespace[26] = 0x20,
                "its FLBAS bits 7:5 read 0x1, reserved in NVM Express 1.4 (Figure 245), so the \
                 format in use may not be the one bits 3:0 name",
            ),
            // With one format, index 1 is also invalid. Report the reserved bit first.
            (
                |f| f.namespace[26] = 0x21,
                "its FLBAS bits 7:5 read 0x1, reserved in NVM Express 1.4 (Figure 245), so the \
                 format in use may not be the one bits 3:0 name",
            ),
            (
                |f| f.namespace[26] = 0x80,
                "its FLBAS bits 7:5 read 0x4, reserved in NVM Express 1.4 (Figure 245), so the \
                 format in use may not be the one bits 3:0 name",
            ),
            (
                |f| f.namespace[131] = 0x04,
                "its LBA format in use has bits 31:26 at 0x1, reserved in NVM Express 1.4 \
                 (Figure 246)",
            ),
            (
                |f| f.namespace[29] = 0x10,
                "its DPS bits 7:4 read 0x1, reserved in NVM Express 1.4 (Figure 245)",
            ),
            // The largest count and reserved fields the namespace can report.
            (
                |f| f.namespace[25] = 0xFF,
                "it lists 256 LBA formats, more than the 16 NVM Express 1.4 allows (Figure 245), \
                 so the format in use may not be the one FLBAS bits 3:0 name",
            ),
            (
                |f| f.namespace[26] = 0xE0,
                "its FLBAS bits 7:5 read 0x7, reserved in NVM Express 1.4 (Figure 245), so the \
                 format in use may not be the one bits 3:0 name",
            ),
            (
                |f| f.namespace[131] = 0xFC,
                "its LBA format in use has bits 31:26 at 0x3f, reserved in NVM Express 1.4 \
                 (Figure 246)",
            ),
            (
                |f| f.namespace[29] = 0xF0,
                "its DPS bits 7:4 read 0xf, reserved in NVM Express 1.4 (Figure 245)",
            ),
        ];
        for (change, words) in cases {
            let fake = self::fake(crate::gpt_image::image(), 9);
            change(&mut fake.borrow_mut());
            let mut ran = run(&fake);
            assert_eq!(ran.lines[0], format!("{start}{words}"));
            assert!(ran.lines[0].len() < Line::CAPACITY);
            ran.read.at = Location {
                segment: 0xFFFF,
                bus: 0xFF,
                device: 0x1F,
                function: 7,
            };
            let widest = namespace_line(&ran.read);
            assert_eq!(
                widest.as_str(),
                format!("BISMUTH KERNEL NVME NAMESPACE ERROR: ffff:ff:1f.7 {words}")
            );
            assert!(widest.as_str().len() < Line::CAPACITY);
            assert_eq!(
                ran.lines[1],
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=3; left enabled with its \
                 admin queues, no I/O queue"
            );
            assert_eq!(ran.lines.len(), 2);
            assert_eq!(ran.read.left, Left::Admin);
            // No frame asked for, so no I/O queue made; only the two Identify
            // commands sent, no Read; nothing reset.
            assert!(!ran.asked && ran.io.is_none());
            let f = fake.borrow();
            assert_eq!(f.commands.len(), 2);
            assert!(
                f.commands
                    .iter()
                    .all(|(q, c)| *q == 0 && c.opcode() == 0x06)
            );
            assert!(!f.writes.iter().any(|(at, _)| *at == 0x14 || *at >= 0x1008));
            assert!(ran.space.writes.is_empty());
        }
        // RP, bits 25:24 of the format, is not reserved, and 16 formats is
        // the most, not too many.
        let fake = self::fake(crate::gpt_image::image(), 9);
        fake.borrow_mut().namespace[131] = 0x03;
        fake.borrow_mut().namespace[25] = 15;
        assert!(run(&fake).lines[2].contains(" copy=primary "));
    }
}
