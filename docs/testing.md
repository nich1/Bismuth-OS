# How Bismuth is tested

The aim is that a mistake is caught by a machine before a person has to
notice it. Every kind of test is a `cargo xtask` command, so a developer, an
agent and the pull request checks all run exactly the same thing.

## The layers

| Layer | What it catches | When it runs | Status |
|---|---|---|---|
| Compiler and lints | Type errors, undocumented unsafe code | Every build | In place |
| Unit tests on the development machine | Logic bugs in code that needs no hardware | Every pull request | In place for `xtask`, every library, and the parts of the boot stage and the kernel that need no hardware |
| Boot scenarios in QEMU | The system not working end to end | Every pull request | Thirty-two scenarios, below |
| Before-and-after snapshots | Growth nobody explained | Every pull request | One snapshot, footprint; the rest planned |
| Mutation testing | Tests that still pass when the code is broken | On changed code, by the implementer and the verifier; nightly planned | `cargo xtask mutate`, below; not a step of `check` |
| Miri | Undefined behaviour in unsafe code | Every pull request | Planned, with the first unsafe data structure |
| Fuzzing | Crashes on hostile input | Nightly | Planned. The ELF reader, the hand-off reader, the ACPI reader and the GPT reader each have a fixed-seed corruption test among their unit tests |
| Proofs | Core rules holding for every possible input | Every pull request that touches the core | Planned, with the memory manager |
| Benchmarks with thresholds | Slowdowns | Every pull request | Planned, once there is something to measure |
| A run on real hardware | Whatever QEMU hides | At milestones | Planned |

Nightly jobs run on the code host's own machines. Agents only look at what
fails.

## Boot scenarios

`cargo xtask test` builds the boot stage and the kernel with their
`qemu-exit` features, and a few more boot stage and kernel files built to
fail on purpose, then boots QEMU once per scenario, each on its own disk
under `target/boot-scenarios`. Each must print `BISMUTH BOOT OK` and then
its own lines on the serial port, in order, and QEMU must exit with the
expected code within two minutes. The expected lines are worked out from
the same kernel file on the development machine: its entry point, its
segments, its size and the checksum of its pages; and from the memory
QEMU is given: the map of physical memory's reach, pages and tables, and
the range the usable pages must fall in; and from QEMU's machine: the
interrupt hardware its ACPI tables describe.

There are thirty-two scenarios: a good boot, kernel files that are
missing, empty, damaged or cannot be placed, a processor without
no-execute pages, a kernel that panics, a damaged hand-off structure, a
hand-off structure with damaged physical map fields, one whose map base
is moved to where nothing is mapped (the kernel's first read through it
faults), a good boot with 5 GiB, memory above 4 GiB, a good boot with two
processors and room for four, five where the kernel cannot read the ACPI
tables (no root pointer; one at 2 GiB, past the reach with 256 MiB and in
a block the map leaves out with 5 GiB; one in the legacy hole at 640 KiB;
a MADT with one bit flipped), and nine deliberate faults, two of them
through the map of physical memory. Three run with 5 GiB,
`large-memory`, `acpi-root-in-hole` and the fault `fault-read-hole`; the
rest, among them `fault-run-map`, run with 256 MiB. Every scenario whose
kernel ends normally expects its ACPI line. `docs/boot.md`, "How it is
tested", lists them with their lines, and `docs/kernel.md` describes the
fault scenarios and the ACPI tables. Without hardware acceleration a 256 MiB boot takes about 1.5 s
on the development machine and a 5 GiB one about 2 s; the code host's
machines have not been timed.

Exit code 65 means the kernel ran and printed its line, 67 that it
panicked, refused its entry state or the hand-off structure, found the
map of physical memory wrong, could not read the ACPI tables, or reported
a fault; 35 means the boot stage reported a failure. All come from the
`isa-debug-exit` device, so a failing scenario ends in seconds instead of
waiting for the time limit. All scenarios run even when one fails. Each
prints its name and time, and a passing one the lines it matched as the
boot printed them, so where an expected line has a range or a `?`, the
value seen is shown.

## The kernel file

Two steps of `cargo xtask check` look at the kernel file itself:

- `kernel file` runs the ELF reader and the placement rules on the lean
  kernel file on the boot disk, and checks that it loads the same pages as
  the full file kept next to the build (`docs/boot.md`, "The kernel file").
- `reproducible kernel file` builds the kernel again in a copy of the
  repository in the system's temporary folder, and fails unless the
  linker's file, the full file and the lean file are the same bytes as the
  ones built here. It takes a few seconds.

## Mutation testing

A test that passes proves little until it has been seen to fail. `cargo
xtask mutate` breaks the code in one small way, builds it, runs the tests,
puts the code back, and does the same for the next change, then reports
each change no test noticed. The implementer runs it on the code it wrote
and the verifier on the code it checks, in place of breaking the code by
hand or with a script of their own.

```sh
cargo xtask mutate --package bismuth-timers               # a library's own tests
cargo xtask mutate --file gpt/src/lib.rs --lines 400-460  # only the new lines
cargo xtask mutate --file kernel/src/physical.rs          # tested through xtask
cargo xtask mutate --package bismuth-gpt --only compare,guard --limit 30 --seed 4
cargo xtask mutate --package bismuth-gpt --list           # what it would change
```

`--package` takes a package's source files: those its crate roots reach
through `mod` declarations, without `#[cfg(test)]` modules, `tests.rs`
files and anything in a `tests` folder; `--file` takes one of them. The
tests are `cargo test --package <its package>`, except for a file of the
boot stage or the kernel that `xtask` compiles in as a test module (see the
top of `xtask/src/main.rs`): those run as `--package xtask <module>`, for
example `--package xtask kernel_physical`. `--test "<arguments>"` gives
other arguments for `cargo test`. `--only` and `--lines` narrow the
changes; `--limit` with an optional `--seed` (1 if not given) takes a
sample, the same one every time for the same arguments. `--timeout` bounds
one test run in seconds; by default the limit is five times the unchanged
run's time, and at least 10 seconds. `--list` prints the changes and runs
nothing.

### The changes

| Kind | What it does | What it leaves alone |
|---|---|---|
| `compare` | `<` and `<=`, `>` and `>=`, `==` and `!=`, each for the other | `<` and `>` around generic arguments (`Vec<u8>`, `::<T>`, `fn f<T>`), `->`, `=>` |
| `arith` | `+` and `-`, `*` and `/`, `+=` and `-=`, `*=` and `/=` | A sign (`-x`), a dereference (`*p`), `*const` |
| `method` | `checked_`, `wrapping_` and `saturating_`: `add` and `sub`, `mul` and `div` | Other methods, and a function of that name not called as a method or path |
| `logic` | `&&` and `\|\|` | `&&x` (a reference to a reference), `\|\| x` (a closure) |
| `bool` | `true` and `false` | |
| `not` | A `!` that negates (logical or bitwise) removed | `!=`, a macro's `!`, `-> !` |
| `int` | An integer literal: 0 made 1, any other made one more and one less, in its own base and digits | Array lengths and repeat counts (`[u8; 4]`, `[0; 4]`'s 4), tuple fields (`t.0`), generic arguments, attributes, floats |
| `shift` | `<<` and `>>`, `<<=` and `>>=` | `>>` closing two generic argument lists |
| `guard` | `if <condition> { return ...; }` removed, when the block is that one statement, there is no `else` and the condition has no `?` | `else if`, a block of several statements, an `if` used as a value |
| `return` | `return Err(...);` or `return None;` removed, as a statement | One that is the whole of a guard (that is `guard`), one in a match arm (`=> return Err(...)`) |

Nowhere does it change comments, doc comments, strings and characters in
any form, attributes, an item or statement under `#[cfg(test)]` or
`#[test]`, a `const` assertion (`const _: () = ...`, `const X: () = ...`,
a `const { ... }` block), `macro_rules!` definitions, or the type-only
parts of the code: function signatures, `impl` and `trait` headers,
`where` clauses, `struct`, `enum` and `union` items, `type` aliases and
`use` declarations. It reads the source with a scanner of its own, not a
parser, so a `<` after a name that looks like a type (a capital and a small
letter, a single capital, a primitive type) is taken as generic: in
`Kind::A < x` it is wrongly left alone, and a guess the other way makes a
change that does not build, which costs only time.

### Where it works, and what that costs

It never writes in the working tree. It keeps a copy of the repository in
`target/mutate/repo` that holds exactly the files git sees (tracked, and
untracked but not ignored), so an uncommitted change is tested as it is;
each run first refreshes it, writing only the files that differ and
removing those git no longer sees. The copy is a git repository of its
own, since some of `xtask`'s tests list the files with git. It builds in
the copy's own `target` folder, so the caller's build is not disturbed. The
first run builds the packages the tests need from nothing (on the
development machine about 1 s for `bismuth-timers` and 4 s for `xtask`);
later runs rebuild only what changed.
One run at a time per checkout: two would write the same copy.

Each change is written in the copy, built with `cargo test --no-run`,
which rebuilds only the changed package and what depends on it, and its
test programs run directly, one after another. A run ends at the first
test libtest reports as failed, without waiting for the slower tests, so
a change that is noticed costs little more than its build. On the
development machine a change took 0.8 s on average on `bismuth-timers`
(a 0.5 s build; a change no test notices waits for all its tests, 2.7 s),
all 643 of its changes 8 min 39 s; 0.8 s on `bismuth-gpt`, all 378 in
5 min 15 s; and 1.1 to 1.4 s on `kernel/src/physical.rs` tested through
`xtask`. Before any change it runs the tests unchanged, and
stops if they fail or do not build; it then times one rebuild and says how
many changes there are and about how long they will take.

A run stopped at any point, by Ctrl-C or by killing it, leaves the working
tree as it was; the copy may be left holding one change, and the next run's
refresh puts it back. A test run past its limit is killed with every
process it started (`taskkill /T` on Windows; on Linux and macOS each
descendant found with `pgrep -P`).

### Reading the report

Each change gets one line as it finishes, with the file, the line, the
kind, the line before and after, and one of:

- `noticed by <test>`: a test failed (the first one libtest named);
- `NOT NOTICED`: every test passed;
- `did not build`: the change does not compile, so it says nothing about
  the tests, and is not counted as noticed;
- `timed out`: the tests ran past the limit, as when a loop no longer ends.

The end has the four counts and the changes no test noticed as a list to
paste into a pull request. A change not noticed is a gap in the tests or a
change that makes no difference (an equivalent mutant: `a > b` and
`a >= b` choosing the larger of two numbers); say which, and test the
gaps. The exit code is 0 when the run completed, whatever the counts, 2
for a mistake in the arguments, and 1 when the tests fail or do not build
unchanged.

### What it cannot do

- It sees only the changes above, one at a time; it does not delete
  statements in general, drop one condition of a chain of `&&`, remove a
  call or a `match` arm, narrow a range (`mbr` to `mbr[..510]`), swap
  arguments, or change a value a test reads from a file. A gap it cannot
  express is still a gap: on `bismuth-gpt` it did not find three of the
  four gaps its verifier found by hand for this reason.
- It runs the unit and integration test programs, not documentation tests.
- A change in code only some targets build, such as `#[cfg(not(test))]`
  code, is never compiled by the tests, so it is reported as not noticed.
- It is not a step of `cargo xtask check` and the CI workflow does not run
  it: one package takes several minutes (`bismuth-timers` has 643 changes),
  and more on a slower or busier machine, too long for every pull request.
- A boot scenario cannot be the test: the tests must be `cargo test`
  programs.

## The font's stored rendering

The display library's unit tests draw a sample text with the library and
compare it, pixel for pixel, with `display/tests/data/sample.txt`, which
holds the pixels as rows of `#` and `.`. A change to a shape or to the
drawing fails the test, and once it is meant, the difference in that file
shows which shapes changed and how. To store a new rendering, run
`cargo test --package bismuth-display` with `BISMUTH_UPDATE_SAMPLE=1` and
commit the file. How the font looks is the owner's call: a picture for a
person, `target/display-sample.ppm`, comes from
`cargo test --package bismuth-display -- --ignored picture`.

## What `cargo xtask check` prints

Each step prints one line starting `check: <step>: `, among the tools' own
output: `ok`, `ok, <note>`, `NOT RUN: <where it looked for QEMU>` or
`FAILED: <reason>`. Every further line of a reason starts `check: <step>: `
too. A step that panics has failed, with the reason `panicked: <message>`.
The last line is the verdict: `check passed` (exit code 0), `check FAILED
at <step>` (1), or, when only the boot test could not run for lack of QEMU,
`boot test NOT RUN: QEMU is not installed` (3).

With `BISMUTH_REQUIRE_QEMU` set, a missing QEMU fails the check instead.
Any value but empty and `0` sets it, `false` among them. The CI workflow
sets it to `1`.

The unit tests in `xtask/src/check_tests.rs` hold the list of steps to the
workspace: each package built for the development machine has its unit
tests and its lints with `--all-targets`, the boot stage and the kernel
their lints for their own targets with and without `qemu-exit`, and every
lint step ends with `-D warnings`.

## Rules

- **Nothing merges with a failing check.**
- **Failing first.** Every change comes with a test that is shown to fail
  without it and pass with it.
- **Every bug gets a regression test before its fix.**
- **A flaky test is a bug.** It is fixed or deleted, never retried until it
  passes.
- **Tests are reviewed like code.** A test that cannot fail is worse than no
  test, because it looks like protection.

## Before-and-after snapshots

A normal test asks whether a feature worked. A snapshot asks what the feature
left behind. The system reports its state as plain, sorted text; the expected
report is stored in the repository; every pull request shows the difference,
and each changed line has to be explained. Growth nobody explained fails the
check.

The footprint snapshot exists; every other snapshot below is planned, and
each arrives with the feature it measures.

### Footprint (in place)

`cargo xtask snapshot` builds the boot image and prints the footprint report.
`cargo xtask snapshot --update` prints it and also stores it in
`snapshots/footprint.txt`. The stored file is the expected report, and it is
committed like any other file.

The report is sorted `key: value` lines. Today it holds:

- `boot image bytes`: the size of the built boot image, `BOOTX64.EFI`, the
  file the firmware loads.
- `kernel file bytes` and `kernel loaded pages`: the size of the lean
  kernel file the boot stage reads, `KERNEL.ELF`, and how many pages its
  segments take once placed, for the kernel built without test features.
- `third-party packages`: how many packages in `Cargo.lock` come from outside
  the repository. The project has no dependencies, so this is 0.
- `unsafe blocks in <file>`, `unsafe fn declarations in <file>`,
  `unsafe attributes in <file>`, `unsafe extern blocks in <file>` and
  `unsafe impls in <file>`: for each Rust file under `boot/src`,
  `kernel/src`, `acpi/src`, `apic/src`, `descriptors/src`, `display/src`,
  `elf/src`, `frames/src`, `gpt/src`, `handoff/src`, `nvme/src`,
  `paging/src`, `pci/src` and `timers/src`,
  how many `unsafe { ... }` blocks, `unsafe fn` declarations, `#[unsafe(...)]`
  attributes (such as `#[unsafe(no_mangle)]` and `#[unsafe(naked)]`),
  `unsafe extern` blocks and `unsafe impl`s it contains. `unsafe` marks code
  the compiler cannot check for memory safety, so its count is a rough
  measure of how much code has to be trusted by hand.

`cargo xtask check` builds the image again, makes the report and compares it
with the stored one before it runs the boot test. If they differ, the check
fails and prints every line that changed: a line that was only in the stored
report starts with `-`, a line that is only in the new one starts with `+`.
A changed value shows as the old line above the new one:

```text
- boot image bytes: 12288
+ boot image bytes: 12800
```

If the change is intended, run `cargo xtask snapshot --update`, commit the new
`snapshots/footprint.txt`, and explain each changed line in the pull request.
If it is not, remove whatever caused it.

Limits to know about:

- The boot image is padded to a multiple of 512 bytes, so its size only
  changes in steps of 512. Growth smaller than that can go unseen. The unsafe
  counts do not have this limit.
- `unsafe trait` declarations are not counted; there are none yet.
- The counter reads source text, so `unsafe` written out by a macro (a piece
  of code that generates code) is not seen.
- Planned: the work needed to reach the first line of output. It is not
  measured yet.

### Performance

| Snapshot | What it shows |
|---|---|
| Kernel memory | Pages in use per component, and a count of every live kernel object by type |
| Exact leak test | An operation repeated a thousand times must return every counter to where it started |
| Crossing counts | Messages and process switches each operation takes, such as opening a file |
| Instruction counts | Processor instructions an operation executes, which is repeatable where timing is not |

### Security

| Snapshot | What it shows |
|---|---|
| Attack surface | What a change adds: unsafe blocks, system calls, message interfaces, components trusted to share memory with the core, dependencies |
| Permissions | What each process is allowed to touch, before and after an operation |
| Memory map | No memory both writable and executable; no program able to see kernel memory or another program's memory unless it was shared on purpose |
| No leftovers | Memory freed by one process holds none of its contents when handed to another |
| Crash and recover | After a driver is killed and restarted, the snapshot matches the one from before |

## Evidence in a pull request

A pull request does not say "tested". It shows the commands that were run and
what they printed, including the new test failing before the change and
passing after. It says plainly what was not run. The template in
`.github/pull_request_template.md` has a section for this.
