//! Tests for one queue pair's bookkeeping, against a fake controller that
//! keeps its own side of the queues as the NVM Express Base Specification
//! 1.4 has it (4.1, 4.6): it consumes what the tail doorbell gives, and
//! posts completions with its own phase tag at its own tail, late, with
//! errors, for commands never sent, and across many passes of both queues.

// Tests index and add freely; the crate's lints are for the library itself.
#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use super::*;
use crate::{Admin, CommandStatus, DataPointer, Identify};
use std::collections::VecDeque;

/// A controller's side of one queue pair, as the specification has it
/// (4.1, 4.6): it reads the host's submission queue from its own head up to
/// the tail the last doorbell gave, keeps what it consumed until told to
/// complete it, and posts completions at its own tail with its own phase
/// tag, no further than one slot short of the head the host last gave back.
struct Fake {
    sq: Vec<[u8; 64]>,
    cq: Vec<[u8; 16]>,
    /// What the controller has read of the submission queue.
    sq_head: u32,
    /// The tail the host last rang.
    rung_tail: u32,
    /// The completion slot it writes next, and the phase tag it writes.
    cq_tail: u32,
    phase: bool,
    /// The head the host last gave back.
    rung_head: u32,
    /// Commands consumed, not yet completed: their identifiers.
    consumed: VecDeque<u16>,
    /// The queue identifier it reports.
    queue: u16,
}

impl Fake {
    fn new(sq: u32, cq: u32) -> Fake {
        Fake {
            sq: vec![[0; 64]; sq as usize],
            cq: vec![[0; 16]; cq as usize],
            sq_head: 0,
            rung_tail: 0,
            cq_tail: 0,
            phase: true,
            rung_head: 0,
            consumed: VecDeque::new(),
            queue: 0,
        }
    }

    /// The host's side: places the command as `submitted` says, then rings.
    fn host_submit(&mut self, submitted: &Submitted) {
        self.sq[usize::from(submitted.slot)] = *submitted.command.bytes();
        self.rung_tail = u32::from(submitted.tail);
    }

    /// Reads every entry up to the tail rung.
    fn consume(&mut self) {
        while self.sq_head != self.rung_tail {
            let command = Command::from_bytes(self.sq[self.sq_head as usize]);
            self.consumed.push_back(command.command_id());
            self.sq_head = (self.sq_head + 1) % self.sq.len() as u32;
        }
    }

    /// Posts a completion for `id` with status field `status` (bits 15:1 of
    /// DW3's upper half, SC and SCT), reporting `sq_head` as SQHD; refused
    /// (false) when the completion queue is full.
    fn post_raw(&mut self, id: u16, status: u16, sq_head: u32) -> bool {
        let next = (self.cq_tail + 1) % self.cq.len() as u32;
        if next == self.rung_head {
            return false;
        }
        let mut entry = [0u8; 16];
        entry[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        entry[8..10].copy_from_slice(&(sq_head as u16).to_le_bytes());
        entry[10..12].copy_from_slice(&self.queue.to_le_bytes());
        entry[12..14].copy_from_slice(&id.to_le_bytes());
        let field = status << 1 | u16::from(self.phase);
        entry[14..16].copy_from_slice(&field.to_le_bytes());
        self.cq[self.cq_tail as usize] = entry;
        self.cq_tail = next;
        if next == 0 {
            self.phase = !self.phase;
        }
        true
    }

    /// Completes the oldest command consumed, successfully.
    fn complete_oldest(&mut self) -> Option<u16> {
        let id = *self.consumed.front()?;
        if self.post_raw(id, 0, self.sq_head) {
            self.consumed.pop_front();
            return Some(id);
        }
        None
    }

    /// The entry at `slot`, as the host reads it.
    fn read(&self, slot: u16) -> Completion {
        Completion::from_bytes(self.cq[usize::from(slot)])
    }
}

/// The host polls once: what it read, and the head doorbell rung if the
/// entry was new.
fn host_poll(pair: &mut Pair, fake: &mut Fake) -> Polled {
    let polled = pair.poll(fake.read(pair.completion_slot()));
    match polled {
        Polled::Done(posted) | Polled::Stray { posted, .. } => {
            fake.rung_head = u32::from(posted.head);
        }
        Polled::Empty => {}
    }
    polled
}

fn identify() -> Command {
    Admin::Identify {
        target: Identify::Controller,
        data: DataPointer {
            prp1: 0x7000,
            prp2: 0,
        },
    }
    .encode()
}

#[test]
fn a_pair_is_two_to_65536_entries_a_queue() {
    for (sq, cq) in [(0, 2), (1, 2), (2, 1), (2, 0x1_0001), (0x1_0001, 2)] {
        assert_eq!(Pair::new(0, sq, cq), Err(QueueError::Size), "{sq} {cq}");
    }
    for (sq, cq) in [(2, 2), (64, 256), (0x1_0000, 0x1_0000)] {
        let pair = Pair::new(3, sq, cq).expect("accepted");
        assert_eq!(pair.id(), 3);
        assert_eq!(
            (pair.tail(), pair.head(), pair.completion_slot()),
            (0, 0, 0)
        );
        // The first pass's entries carry phase tag 1 (4.6).
        assert!(pair.phase());
        assert_eq!(pair.outstanding(), 0);
    }
}

#[test]
fn one_command_goes_in_slot_0_and_its_completion_comes_back() {
    let mut pair = Pair::new(0, 64, 256).expect("pair");
    let mut fake = Fake::new(64, 256);
    let submitted = pair.submit(identify()).expect("room");
    assert_eq!(submitted.slot, 0);
    assert_eq!(submitted.tail, 1);
    assert_eq!(submitted.command.command_id(), 0);
    // Only the identifier is set: the rest is the entry as built.
    let mut built = identify();
    built.set_command_id(0);
    assert_eq!(submitted.command, built);
    assert_eq!(pair.outstanding(), 1);
    fake.host_submit(&submitted);
    // Not completed yet: the slot still holds the 0 the host cleared.
    assert_eq!(host_poll(&mut pair, &mut fake), Polled::Empty);
    assert_eq!(pair.completion_slot(), 0);
    fake.consume();
    assert_eq!(fake.complete_oldest(), Some(0));
    let Polled::Done(posted) = host_poll(&mut pair, &mut fake) else {
        panic!("not done");
    };
    assert_eq!(posted.head, 1);
    assert_eq!(posted.completion.command_id(), 0);
    assert_eq!(posted.completion.status(), CommandStatus::Success);
    assert_eq!(posted.completion.specific(), 0xDEAD_BEEF);
    assert_eq!(pair.outstanding(), 0);
    assert_eq!(
        (pair.head(), pair.tail(), pair.completion_slot()),
        (1, 1, 1)
    );
    // The slot after holds nothing new.
    assert_eq!(host_poll(&mut pair, &mut fake), Polled::Empty);
}

#[test]
fn a_late_completion_is_waited_for() {
    let mut pair = Pair::new(0, 2, 2).expect("pair");
    let mut fake = Fake::new(2, 2);
    let submitted = pair.submit(identify()).expect("room");
    fake.host_submit(&submitted);
    fake.consume();
    for _ in 0..1000 {
        assert_eq!(host_poll(&mut pair, &mut fake), Polled::Empty);
    }
    // Nothing moved while it waited.
    assert_eq!((pair.completion_slot(), pair.outstanding()), (0, 1));
    assert!(pair.phase());
    fake.complete_oldest();
    assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
}

#[test]
fn a_completion_with_an_error_status_is_done_and_says_so() {
    let mut pair = Pair::new(0, 64, 256).expect("pair");
    let mut fake = Fake::new(64, 256);
    fake.host_submit(&pair.submit(identify()).expect("room"));
    fake.consume();
    // Invalid Field in Command: generic (type 0), code 2; with DNR (bit 15
    // of the status field, here bit 14 of what `post_raw` shifts).
    assert!(fake.post_raw(0, 0x02 | 1 << 14, 1));
    let Polled::Done(posted) = host_poll(&mut pair, &mut fake) else {
        panic!("not done");
    };
    assert_eq!(
        posted.completion.status(),
        CommandStatus::Failure {
            code_type: 0,
            code: 2
        }
    );
    assert!(posted.completion.do_not_retry());
    // Completed, even though it failed: no longer outstanding.
    assert_eq!(pair.outstanding(), 0);
    // Command specific (type 1), and the maker's own (type 7).
    fake.host_submit(&pair.submit(identify()).expect("room"));
    fake.consume();
    assert!(fake.post_raw(1, 1 << 8 | 0x0A, 2));
    let Polled::Done(posted) = host_poll(&mut pair, &mut fake) else {
        panic!("not done");
    };
    assert_eq!(
        posted.completion.status(),
        CommandStatus::Failure {
            code_type: 1,
            code: 0x0A
        }
    );
}

#[test]
fn a_completion_for_a_command_never_sent_is_stray_and_consumed() {
    let mut pair = Pair::new(0, 64, 256).expect("pair");
    let mut fake = Fake::new(64, 256);
    // Nothing sent at all.
    assert!(fake.post_raw(9, 0, 0));
    let polled = host_poll(&mut pair, &mut fake);
    let Polled::Stray { posted, why } = polled else {
        panic!("{polled:?}");
    };
    assert_eq!(why, Stray::Command(9));
    assert_eq!(posted.head, 1);
    // Consumed: the head moved past it, and nothing else changed.
    assert_eq!(
        (pair.completion_slot(), pair.head(), pair.tail()),
        (1, 0, 0)
    );
    // One sent (identifier 0), another completed: identifier 1, and the
    // identifiers past the 64 kept.
    fake.host_submit(&pair.submit(identify()).expect("room"));
    fake.consume();
    for id in [1, 64, 0xFFFF] {
        assert!(fake.post_raw(id, 0, 1));
        let polled = host_poll(&mut pair, &mut fake);
        assert!(
            matches!(polled, Polled::Stray { why: Stray::Command(seen), .. } if seen == id),
            "{polled:?}"
        );
    }
    assert_eq!(pair.outstanding(), 1);
    // The real one still completes.
    assert_eq!(fake.complete_oldest(), Some(0));
    assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
    // Completed twice: the second is stray.
    assert!(fake.post_raw(0, 0, 1));
    assert!(matches!(
        host_poll(&mut pair, &mut fake),
        Polled::Stray {
            why: Stray::Command(0),
            ..
        }
    ));
}

#[test]
fn a_completion_from_another_queue_or_past_the_tail_is_stray() {
    let mut pair = Pair::new(0, 8, 8).expect("pair");
    let mut fake = Fake::new(8, 8);
    fake.host_submit(&pair.submit(identify()).expect("room"));
    fake.consume();
    fake.queue = 1;
    assert!(fake.post_raw(0, 0, 1));
    assert!(matches!(
        host_poll(&mut pair, &mut fake),
        Polled::Stray {
            why: Stray::Queue(1),
            ..
        }
    ));
    fake.queue = 0;
    // One command submitted: the head may be 0 (not yet consumed) or 1,
    // not 2, and not past the queue.
    for head in [2, 7, 8, 0xFFFF] {
        assert!(fake.post_raw(0, 0, head));
        let polled = host_poll(&mut pair, &mut fake);
        assert!(
            matches!(polled, Polled::Stray { why: Stray::Head(seen), .. } if u32::from(seen) == head),
            "{head}: {polled:?}"
        );
    }
    assert_eq!(pair.outstanding(), 1);
    // A head of 0, the command not consumed by the time the entry was
    // made, is inside the queue.
    assert!(fake.post_raw(0, 0, 0));
    assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
    assert_eq!(pair.head(), 0);
}

#[test]
fn the_head_is_checked_in_the_queues_own_order_across_its_end() {
    // Head 6, tail 1 after a wrap of an 8-slot queue: 6, 7, 0 and 1 are
    // inside; 2 to 5 are not.
    let mut pair = Pair::new(0, 8, 64).expect("pair");
    let mut fake = Fake::new(8, 64);
    for _ in 0..6 {
        fake.host_submit(&pair.submit(identify()).expect("room"));
        fake.consume();
        fake.complete_oldest();
        assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
    }
    assert_eq!((pair.head(), pair.tail()), (6, 6));
    for _ in 0..3 {
        fake.host_submit(&pair.submit(identify()).expect("room"));
    }
    assert_eq!(pair.tail(), 1);
    let id = pair.outstanding;
    assert_eq!(id.count_ones(), 3);
    let first = id.trailing_zeros() as u16;
    // 8 is past the queue's last slot: stray, even though counted from the
    // head it would lie before the tail.
    for head in [2u32, 3, 4, 5, 8] {
        assert!(fake.post_raw(first, 0, head));
        assert!(matches!(
            host_poll(&mut pair, &mut fake),
            Polled::Stray {
                why: Stray::Head(_),
                ..
            }
        ));
    }
    for head in [6u32, 7, 0, 1] {
        let id = pair.outstanding.trailing_zeros() as u16;
        assert!(fake.post_raw(id, 0, head));
        assert!(
            matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)),
            "{head}"
        );
        assert_eq!(u32::from(pair.head()), head);
        if pair.outstanding() == 0 {
            break;
        }
    }
    assert_eq!(pair.outstanding(), 0);
}

#[test]
fn a_full_queue_and_a_full_set_of_identifiers_refuse_a_command() {
    // Four slots hold three commands (4.1.2).
    let mut pair = Pair::new(0, 4, 4).expect("pair");
    for slot in 0..3 {
        assert_eq!(pair.submit(identify()).expect("room").slot, slot);
    }
    let before = (pair.tail(), pair.outstanding(), pair.next_id);
    assert_eq!(pair.submit(identify()), Err(QueueError::Full));
    assert_eq!((pair.tail(), pair.outstanding(), pair.next_id), before);
    // 64 identifiers in a queue that has room for more.
    let mut pair = Pair::new(0, 1024, 1024).expect("pair");
    let mut seen = 0u64;
    for _ in 0..64 {
        let id = pair.submit(identify()).expect("room").command.command_id();
        assert!(id < 64);
        assert_eq!(seen & 1 << id, 0, "{id} given twice");
        seen |= 1 << id;
    }
    assert_eq!(seen, u64::MAX);
    assert_eq!(pair.submit(identify()), Err(QueueError::Busy));
    assert_eq!(pair.tail(), 64);
}

#[test]
fn identifiers_go_round_and_skip_those_outstanding() {
    let mut pair = Pair::new(0, 256, 256).expect("pair");
    let mut fake = Fake::new(256, 256);
    // 0 and 1 out; 0 completes; the next is 2, not 0.
    let a = pair.submit(identify()).expect("room");
    let b = pair.submit(identify()).expect("room");
    assert_eq!((a.command.command_id(), b.command.command_id()), (0, 1));
    fake.host_submit(&a);
    fake.host_submit(&b);
    fake.consume();
    fake.complete_oldest();
    assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
    assert_eq!(
        pair.submit(identify()).expect("room").command.command_id(),
        2
    );
    // Round the 64: from 3 to 63, then 0 (free), never 1 (outstanding).
    for expected in 3..64 {
        assert_eq!(
            pair.submit(identify()).expect("room").command.command_id(),
            expected
        );
    }
    assert_eq!(
        pair.submit(identify()).expect("room").command.command_id(),
        0
    );
    assert_eq!(pair.submit(identify()), Err(QueueError::Busy));
}

#[test]
fn many_commands_wrap_both_queues_and_turn_the_phase_over() {
    // Queues of 4 and 3 slots, up to three commands out, completions held
    // back and let go in bursts: every command completes exactly once, in
    // the order the controller completes them, across hundreds of passes.
    let mut pair = Pair::new(0, 4, 3).expect("pair");
    let mut fake = Fake::new(4, 3);
    let mut sent = VecDeque::new();
    let mut completed = 0u32;
    let mut phases = std::collections::BTreeSet::new();
    let mut flips = 0;
    let mut last_phase = pair.phase();
    for round in 0..2000u32 {
        while let Ok(submitted) = pair.submit(identify()) {
            sent.push_back(submitted.command.command_id());
            fake.host_submit(&submitted);
            if round % 3 == 0 {
                break;
            }
        }
        fake.consume();
        for _ in 0..(round % 4) {
            fake.complete_oldest();
        }
        loop {
            phases.insert(pair.phase());
            match host_poll(&mut pair, &mut fake) {
                Polled::Empty => break,
                Polled::Done(posted) => {
                    assert_eq!(Some(posted.completion.command_id()), sent.pop_front());
                    completed += 1;
                }
                stray => panic!("round {round}: {stray:?}"),
            }
            if pair.phase() != last_phase {
                flips += 1;
                last_phase = pair.phase();
            }
        }
    }
    assert!(completed > 1000, "{completed}");
    assert!(flips > 300, "{flips}");
    assert_eq!(phases.len(), 2);
    // What is left out completes too.
    while fake.complete_oldest().is_some() {
        while let Polled::Done(posted) = host_poll(&mut pair, &mut fake) {
            assert_eq!(Some(posted.completion.command_id()), sent.pop_front());
        }
    }
    assert!(sent.is_empty());
    assert_eq!(pair.outstanding(), 0);
    assert_eq!(pair.head(), pair.tail());
}

#[test]
fn an_entry_left_from_the_last_pass_is_not_new() {
    // Two slots: after two completions the queue has wrapped and expects
    // phase 0; slot 0 still holds the first pass's entry, phase 1, with a
    // command identifier that is outstanding again. It is not new.
    let mut pair = Pair::new(0, 4, 2).expect("pair");
    let mut fake = Fake::new(4, 2);
    for _ in 0..2 {
        fake.host_submit(&pair.submit(identify()).expect("room"));
        fake.consume();
        fake.complete_oldest();
        assert!(matches!(host_poll(&mut pair, &mut fake), Polled::Done(_)));
    }
    assert!(!pair.phase());
    assert_eq!(pair.completion_slot(), 0);
    // Identifier 2 goes out; slot 0 holds identifier 0's old entry.
    fake.host_submit(&pair.submit(identify()).expect("room"));
    fake.consume();
    assert_eq!(host_poll(&mut pair, &mut fake), Polled::Empty);
    fake.complete_oldest();
    let Polled::Done(posted) = host_poll(&mut pair, &mut fake) else {
        panic!("not done");
    };
    assert_eq!(posted.completion.command_id(), 2);
    assert!(!posted.completion.phase());
}

#[test]
fn the_slots_and_doorbell_values_reach_the_last_of_65536() {
    let mut pair = Pair::new(0, 0x1_0000, 0x1_0000).expect("pair");
    pair.tail = 0xFFFE;
    pair.head = 0xFFFE;
    let submitted = pair.submit(identify()).expect("room");
    assert_eq!((submitted.slot, submitted.tail), (0xFFFE, 0xFFFF));
    let submitted = pair.submit(identify()).expect("room");
    assert_eq!((submitted.slot, submitted.tail), (0xFFFF, 0));
    // The completion queue's last slot, and the roll to 0 that turns the
    // phase over.
    pair.completion_head = 0xFFFF;
    let mut entry = [0u8; 16];
    entry[8..10].copy_from_slice(&0u16.to_le_bytes());
    entry[12..14].copy_from_slice(&submitted.command.command_id().to_le_bytes());
    entry[14] = 1;
    let Polled::Done(posted) = pair.poll(Completion::from_bytes(entry)) else {
        panic!("not done");
    };
    assert_eq!(posted.head, 0);
    assert!(!pair.phase());
    assert_eq!(pair.head(), 0);
}

#[test]
fn the_distance_from_head_to_slot_counts_forward_round_the_end() {
    assert_eq!(distance(0, 0, 8), 0);
    assert_eq!(distance(2, 5, 8), 3);
    assert_eq!(distance(6, 7, 8), 1);
    // Round the end: 6, 7, 0, 1.
    assert_eq!(distance(6, 0, 8), 2);
    assert_eq!(distance(6, 1, 8), 3);
    assert_eq!(distance(7, 6, 8), 7);
    assert_eq!(distance(0xFFFF, 0, 0x1_0000), 1);
}

#[test]
fn a_free_identifier_is_found_past_those_still_outstanding() {
    // All 64 out, then 5 and 10 completed: the search starts at 0 (after
    // 63), which is outstanding, and finds 5, then 10, then none.
    let mut pair = Pair::new(0, 1024, 1024).expect("pair");
    for _ in 0..64 {
        pair.submit(identify()).expect("room");
    }
    for id in [5u16, 10] {
        let mut entry = [0u8; 16];
        entry[12..14].copy_from_slice(&id.to_le_bytes());
        entry[14] = 1;
        assert!(matches!(
            pair.poll(Completion::from_bytes(entry)),
            Polled::Done(_)
        ));
    }
    assert_eq!(
        pair.submit(identify()).expect("room").command.command_id(),
        5
    );
    assert_eq!(
        pair.submit(identify()).expect("room").command.command_id(),
        10
    );
    assert_eq!(pair.submit(identify()), Err(QueueError::Busy));
}
