//! The bookkeeping of one queue pair, a submission queue and the completion
//! queue its commands complete to, as numbers: which slot a command goes in
//! and what the tail doorbell is written with, which identifier it carries,
//! whether the entry at the completion queue's head is new (its phase tag),
//! which command it completes, and what the head doorbell is written with.
//! Nothing here touches memory or registers: the caller writes the entry
//! into the slot given, rings the doorbell with the value given, reads the
//! completion entry at the slot given and hands its bytes over.
//!
//! From the NVM Express Base Specification, revision 1.4: 4.1, "Submission
//! Queue & Completion Queue Definition" (the tail and head pointers, their
//! roll to zero, the phase tag's use), 4.1.1 and 4.1.2 (empty and full),
//! 4.1.3 (two to 64 Ki slots), 4.2 (the command identifier, CDW0 31:16),
//! 4.6 (the completion entry's SQ head pointer, SQ identifier, command
//! identifier and phase tag, which starts at 1 after CC.EN is set and is
//! inverted on each pass), 3.1.24 and 3.1.25 (the doorbells take the new
//! tail and the new head).

use crate::{Command, Completion};

#[cfg(test)]
mod tests;

/// How many commands one pair keeps outstanding at most: identifiers 0 to
/// 63, one bit each of a word. The specification allows 64 Ki (4.6); a
/// driver that wants more widens the record.
pub const MAX_OUTSTANDING: u32 = 64;

/// Why a pair refused to be made or a command to be submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// A queue of fewer than 2 or more than 65,536 entries (4.1.3).
    Size,
    /// The submission queue is full: its head is one past its tail (4.1.2).
    Full,
    /// Every one of the [`MAX_OUTSTANDING`] identifiers is outstanding.
    Busy,
}

/// Why a new completion entry is not one the pair expected. The entry is
/// consumed all the same, so that the queue's head moves past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stray {
    /// Its SQ identifier names another submission queue.
    Queue(u16),
    /// Its command identifier is not that of a command outstanding: one
    /// never sent, or one already completed.
    Command(u16),
    /// Its SQ head pointer is not between the head last reported and the
    /// tail, both included, in the queue's own order: it says the
    /// controller consumed entries that were never submitted.
    Head(u16),
}

/// A command placed: the slot to write it in, the entry itself with its
/// identifier set, and the value to write to the tail doorbell once it is
/// in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Submitted {
    /// The submission queue slot, from 0.
    pub slot: u16,
    /// The 64 bytes to write there.
    pub command: Command,
    /// The new tail, for the tail doorbell (3.1.24).
    pub tail: u16,
}

/// A new completion entry, consumed: the entry, and the value to write to
/// the head doorbell (3.1.25) to give its slot back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Posted {
    /// The entry as read.
    pub completion: Completion,
    /// The new head.
    pub head: u16,
}

/// What the entry at the completion queue's head was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polled {
    /// Not new: its phase tag is the one the queue's last pass left there
    /// (or, on the first pass, the 0 the host cleared it to).
    Empty,
    /// New, and the completion of a command outstanding, which no longer
    /// is; the submission queue's head moved to its SQ head pointer.
    Done(Posted),
    /// New, but not the completion of a command outstanding: consumed, and
    /// nothing else changed.
    Stray {
        /// The entry, and the head doorbell's value.
        posted: Posted,
        /// What was wrong with it.
        why: Stray,
    },
}

/// One queue pair's state, as the host keeps it. Not `Copy` or `Clone`: a
/// copy would be a second record of the same queues, and the two would
/// disagree as soon as one was used.
#[derive(Debug, PartialEq, Eq)]
pub struct Pair {
    id: u16,
    submission_entries: u32,
    completion_entries: u32,
    /// The next submission slot to fill.
    tail: u32,
    /// The submission queue's head as the controller last reported it.
    head: u32,
    /// The next completion slot to look at.
    completion_head: u32,
    /// The phase tag a new entry carries on this pass.
    phase: bool,
    /// Bit n set: the command with identifier n is outstanding.
    outstanding: u64,
    /// Where the search for a free identifier starts.
    next_id: u16,
}

/// `index` + 1, rolled to zero at `entries`. `index` is below `entries`,
/// at most 65,536, so the sum fits.
fn next(index: u32, entries: u32) -> u32 {
    let next = index.wrapping_add(1);
    if next >= entries { 0 } else { next }
}

/// How many slots from `from` forward reach `to`, in a queue of `entries`.
/// Both are below `entries`.
fn distance(from: u32, to: u32, entries: u32) -> u32 {
    if to >= from {
        to.wrapping_sub(from)
    } else {
        to.wrapping_add(entries).wrapping_sub(from)
    }
}

impl Pair {
    /// The pair with queue identifier `id` (0 for the admin queues), its
    /// submission queue of `submission_entries` and its completion queue
    /// of `completion_entries`, each 2 to 65,536 (the admin queues allow
    /// 4,096 at most, which [`crate::AdminQueues`] holds; CAP.MQES may
    /// allow fewer for I/O queues, which [`crate::QueueSize`] holds). Both
    /// empty, the first new completion carrying phase tag 1 (4.6, "Phase
    /// Tag").
    pub fn new(
        id: u16,
        submission_entries: u32,
        completion_entries: u32,
    ) -> Result<Pair, QueueError> {
        let fits = |entries: u32| (2..=0x1_0000).contains(&entries);
        if !fits(submission_entries) || !fits(completion_entries) {
            return Err(QueueError::Size);
        }
        Ok(Pair {
            id,
            submission_entries,
            completion_entries,
            tail: 0,
            head: 0,
            completion_head: 0,
            phase: true,
            outstanding: 0,
            next_id: 0,
        })
    }

    /// The queue identifier.
    pub fn id(&self) -> u16 {
        self.id
    }

    /// The submission queue's tail: the next slot to fill.
    pub fn tail(&self) -> u16 {
        // Below `submission_entries`, at most 65,536.
        self.tail as u16
    }

    /// The submission queue's head as last reported.
    pub fn head(&self) -> u16 {
        self.head as u16
    }

    /// The completion slot to read next.
    pub fn completion_slot(&self) -> u16 {
        self.completion_head as u16
    }

    /// The phase tag a new entry in that slot carries.
    pub fn phase(&self) -> bool {
        self.phase
    }

    /// How many commands are outstanding.
    pub fn outstanding(&self) -> u32 {
        self.outstanding.count_ones()
    }

    /// Places `command`: gives it the lowest free identifier at or after the
    /// one after the last given (round the 64), and gives the slot it goes
    /// in and the tail doorbell's new value. Refused, and nothing changed,
    /// if the submission queue is full or every identifier is outstanding.
    pub fn submit(&mut self, mut command: Command) -> Result<Submitted, QueueError> {
        let tail = next(self.tail, self.submission_entries);
        if tail == self.head {
            return Err(QueueError::Full);
        }
        let free = !self.outstanding;
        if free == 0 {
            return Err(QueueError::Busy);
        }
        // The free bits, turned so that `next_id` is bit 0: the first set
        // bit is how far past it the free identifier lies, below 64.
        let ahead = free.rotate_right(u32::from(self.next_id)).trailing_zeros();
        let id = (u32::from(self.next_id).wrapping_add(ahead) & 63) as u16;
        command.set_command_id(id);
        let slot = self.tail as u16;
        self.tail = tail;
        self.outstanding |= 1u64.wrapping_shl(u32::from(id));
        self.next_id = id.wrapping_add(1) & 63;
        Ok(Submitted {
            slot,
            command,
            tail: tail as u16,
        })
    }

    /// Takes `entry`, the 16 bytes read from [`Pair::completion_slot`]:
    /// [`Polled::Empty`] if its phase tag is not this pass's, and nothing
    /// changes; otherwise it is consumed (the head moves on, and the phase
    /// expected turns over when the head rolls to zero) and checked: its
    /// SQ identifier must be the pair's, its command identifier one
    /// outstanding, and its SQ head pointer inside the queue, from the head
    /// last reported up to the tail. Only then is the command no longer
    /// outstanding and the submission queue's head moved.
    ///
    /// Read the entry with its last dword first: a controller that writes
    /// an entry in parts updates the phase tag in its last write (4.6), so
    /// the rest read after a new phase tag is the new entry's.
    pub fn poll(&mut self, entry: Completion) -> Polled {
        if entry.phase() != self.phase {
            return Polled::Empty;
        }
        let head = next(self.completion_head, self.completion_entries);
        if head == 0 {
            self.phase = !self.phase;
        }
        self.completion_head = head;
        let posted = Posted {
            completion: entry,
            head: head as u16,
        };
        if let Some(why) = self.stray(&entry) {
            return Polled::Stray { posted, why };
        }
        // `stray` found the identifier below 64 and outstanding, and the
        // head inside the queue.
        self.outstanding &= !1u64.wrapping_shl(u32::from(entry.command_id()));
        self.head = u32::from(entry.submission_head());
        Polled::Done(posted)
    }

    /// What is wrong with a new `entry`, if anything.
    fn stray(&self, entry: &Completion) -> Option<Stray> {
        let queue = entry.submission_queue();
        if queue != self.id {
            return Some(Stray::Queue(queue));
        }
        let id = entry.command_id();
        if u32::from(id) >= MAX_OUTSTANDING
            || self.outstanding & 1u64.wrapping_shl(u32::from(id)) == 0
        {
            return Some(Stray::Command(id));
        }
        let head = entry.submission_head();
        let at = u32::from(head);
        let n = self.submission_entries;
        if at >= n || distance(self.head, at, n) > distance(self.head, self.tail, n) {
            return Some(Stray::Head(head));
        }
        None
    }
}
