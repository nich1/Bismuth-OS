//! Build, run and test tasks for Bismuth.
//!
//! Run with `cargo xtask <task>`. This is an ordinary program for the
//! development machine, so the same commands work on Windows, Linux and macOS
//! without shell scripts.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use bismuth_elf::place;

#[cfg(test)]
mod check_tests;
#[cfg(test)]
mod command_tables;
mod figures;
mod file_image;
mod footprint;
mod gpt_image;
mod host;
mod map_rows;
mod mutate;
mod screen;
#[cfg(test)]
mod skills;

// The boot stage's report text has no firmware code, so its unit tests run
// here, on the development machine, where the boot stage itself cannot.
#[cfg(test)]
#[path = "../../boot/src/report.rs"]
mod boot_report;
// The same for the order of the calls that end boot services. Named as in
// the boot stage, where the report text finds it as `crate::leave`.
#[cfg(test)]
#[path = "../../boot/src/leave.rs"]
mod leave;
// The same for building the hand-off structure from the memory map.
#[cfg(test)]
#[path = "../../boot/src/handoff.rs"]
mod handoff;
// The same for what it records of the firmware's display.
#[cfg(test)]
#[path = "../../boot/src/display.rs"]
mod display;
// The console GOP tests supply their own firmware table. Other boot functions,
// public re-exports and the boot-only qemu-exit feature are unused on the host.
#[cfg(test)]
use boot_report as report;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../boot/src/memory.rs"]
mod memory;
#[cfg(test)]
#[allow(dead_code, unused_imports, unexpected_cfgs)]
#[path = "../../boot/src/uefi.rs"]
mod uefi;

// The same for sizing, building and checking the map of physical memory.
#[cfg(test)]
#[path = "../../boot/src/physical.rs"]
mod physical;
// The same for the kernel's checks of the state it was entered in.
#[cfg(test)]
#[path = "../../kernel/src/entry.rs"]
mod kernel_entry;
// And for its fault report and the frame its entry stubs build.
#[cfg(test)]
#[path = "../../kernel/src/fault.rs"]
mod kernel_fault;
// And for its arithmetic of physical addresses and its proof of the map.
#[cfg(test)]
#[path = "../../kernel/src/physical.rs"]
mod kernel_physical;
// The real DMA lender runs against owned host backing in physical tests.
#[cfg(test)]
#[path = "../../kernel/src/dma.rs"]
mod kernel_dma;
#[cfg(test)]
#[path = "../../kernel/src/proof.rs"]
mod kernel_proof;
// And for what it reads of the ACPI tables and the line it prints.
#[cfg(test)]
#[path = "../../kernel/src/acpi.rs"]
mod kernel_acpi;
// And for what it gives the frame tracker, and its leak test.
#[cfg(test)]
#[path = "../../kernel/src/frames.rs"]
mod kernel_frames;
// And for the layout of its half of the address range, the switch to its
// own table and the device area. Its lines are built with the ACPI
// reading's line type, which it finds as `crate::acpi`, as in the kernel.
#[cfg(test)]
#[path = "../../kernel/src/space.rs"]
mod kernel_space;
// And for device mapping failure retention, without lending host memory.
#[cfg(test)]
#[path = "../../kernel/src/device.rs"]
mod kernel_device;
// And for what it programs the interrupt controllers with, its calibration
// of the timer and its lines.
#[cfg(test)]
#[path = "../../kernel/src/timing.rs"]
mod kernel_timing;
#[cfg(test)]
use kernel_acpi as acpi;
// And for what it decides about the screen: its tests, and the scale and
// colours the boot test renders the kernel's lines with. Not only for
// tests, since the boot test is not one.
#[path = "../../kernel/src/screen.rs"]
mod kernel_screen;
// And the actual text routing and refusal gate, without screen setup.
#[cfg(test)]
#[path = "../../kernel/src/mirror.rs"]
mod kernel_mirror;
// And for its walk of the PCI buses, which finds the device area's rules
// as `crate::space`.
#[cfg(test)]
#[path = "../../kernel/src/pci.rs"]
mod kernel_pci;
#[cfg(test)]
use kernel_space as space;
// The kernel's own tables take their frames' tokens from what it gives the
// frame tracker, which they find as `crate::frames`, as in the kernel; and
// that finds its record of ranges in `crate::space`.
#[cfg(test)]
use kernel_frames as frames;
// And for what the walk keeps for drivers and the sizing of an address
// register, which find the walk as `crate::pci`, and for the NVMe
// controller's line, which finds those as `crate::found`.
#[cfg(test)]
#[path = "../../kernel/src/found.rs"]
mod kernel_found;
#[cfg(test)]
#[path = "../../kernel/src/nvme.rs"]
mod kernel_nvme;
// And for its first read from the disk, which finds the controller's steps
// as `crate::nvme`.
#[cfg(test)]
#[path = "../../kernel/src/disk.rs"]
mod kernel_disk;
#[cfg(test)]
#[path = "../../kernel/src/test_console.rs"]
mod test_console;
#[cfg(test)]
#[path = "../../kernel/src/test_file.rs"]
mod test_file;
#[cfg(test)]
use kernel_found as found;
#[cfg(test)]
use kernel_nvme as nvme;
#[cfg(test)]
use kernel_pci as pci;
// And for its place for a record kept for as long as it runs, lent once,
// which the device area and the record of table frames find as
// `crate::lend`.
#[cfg(test)]
#[path = "../../kernel/src/lend.rs"]
mod kernel_lend;
#[cfg(test)]
use kernel_lend as lend;
// The NVMe controller's reset finds the counted waits as `crate::timing`.
#[cfg(test)]
use kernel_timing as timing;

const USAGE: &str = "\
usage: cargo xtask <task>

tasks:
  build   build the boot image and the kernel into target/esp
  run     build, then boot it in QEMU with a window and serial output
  test [--update]
          build, then boot each boot scenario in QEMU without a window and
          check what it printed and how QEMU exited, and its stack figures
          against snapshots/stack.txt; --update stores them there instead
  snapshot [--update]
          build, then print the footprint report; --update also stores it
          in snapshots/footprint.txt
  check   what the CI workflow runs on a pull request: feature map check,
          format, lint, unit tests, footprint snapshot, kernel file checks,
          reproducible kernel file, boot scenarios (not the text checks)
  mutate (--package <name> | --file <path>) [--test \"<cargo test arguments>\"]
          [--only <kind>,...] [--lines <a>-<b>,...]
          [--limit <n> [--seed <n>]] [--timeout <seconds>]
          [--stop-at-first-failure] [--list]
          break the code in small ways, one at a time, in a copy of the
          repository under target/mutate, run the tests on each to their
          end, and report each change no test noticed; kinds: compare,
          arith, method, logic, bool, not, int, shift, guard, return;
          without --test, a file xtask compiles in with #[path] runs that
          module's tests, and a kernel or boot file it does not is refused;
          --lines may be repeated;
          --stop-at-first-failure is faster but stops tests mid-way: not for
          tests that leave files or other state behind

code host tasks (need gh, GitHub's command-line tool):
  issue-list [--label <name>]
          print the number and title of each open issue, one per line
  issue-read <number>
  issue-comment <number> --body-file <path>
  issue-new --title <text> --body-file <path> [--label <name>]
  pr-open --title <text> --body-file <path> [--base <branch>] [--draft]
          push the current branch and open a pull request against the
          base branch, main unless given
  pr-edit --body-file <path>
  pr-ready
  pr-wait [<number>]
          wait for every check on the pull request to finish";

/// The Rust target for programs the UEFI firmware can load.
const UEFI_TARGET: &str = "x86_64-unknown-uefi";
/// The package that becomes the boot image.
const BOOT_PACKAGE: &str = "bismuth-boot";
/// The Rust target for the kernel, which produces an ELF file.
const KERNEL_TARGET: &str = "x86_64-unknown-none";
/// The package that becomes the kernel.
const KERNEL_PACKAGE: &str = "bismuth-kernel";
/// The text the boot stage must print on the serial port.
const BOOT_MARKER: &str = "BISMUTH BOOT OK";
/// What QEMU exited with when the boot stage reported success, before the
/// kernel ran: `(0x10 << 1) | 1`. Nothing exits with it now, since the boot
/// stage jumps to the kernel instead; the tests check no scenario expects it.
#[cfg(test)]
const QEMU_SUCCESS_EXIT: i32 = 33;
/// What QEMU exits with when the boot stage reports that the kernel file is
/// missing or wrong: `(0x11 << 1) | 1`.
const QEMU_FAILURE_EXIT: i32 = 35;
/// What QEMU exits with when the kernel has started and printed its line:
/// `(0x20 << 1) | 1`.
const KERNEL_SUCCESS_EXIT: i32 = 65;
/// What QEMU exits with when the kernel panics: `(0x21 << 1) | 1`.
const KERNEL_FAILURE_EXIT: i32 = 67;
/// The line the kernel prints once it runs.
const KERNEL_MARKER: &str = "BISMUTH KERNEL OK";
/// The line the kernel's panic handler prints.
const KERNEL_PANIC: &str = "BISMUTH KERNEL PANIC";
/// The line the kernel prints once it has loaded its own tables.
const TABLES_MARKER: &str = "BISMUTH KERNEL TABLES OK";
/// How long one boot scenario may take before it is treated as a hang.
const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// Where the boot scenarios' disks are laid out, one folder each.
const SCENARIO_DISKS: &str = "target/boot-scenarios";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["build"] => build(false),
        ["run"] => run(),
        ["test"] => test(false),
        ["test", "--update"] => test(true),
        ["snapshot"] => snapshot(false),
        ["snapshot", "--update"] => snapshot(true),
        ["check"] => check(),
        ["mutate", ref rest @ ..] => return mutate::main(rest),
        ["issue-list"] => host::issue_list(None),
        ["issue-list", "--label", label] => host::issue_list(Some(label)),
        ["issue-read", n] if is_number(n) => host::issue_read(n),
        ["issue-comment", n, "--body-file", body] if is_number(n) => host::issue_comment(n, body),
        ["issue-new", "--title", title, "--body-file", body] => host::issue_new(title, body, None),
        [
            "issue-new",
            "--title",
            title,
            "--body-file",
            body,
            "--label",
            label,
        ] => host::issue_new(title, body, Some(label)),
        ["pr-open", "--title", title, "--body-file", body] => {
            host::pr_open(title, body, "main", false)
        }
        ["pr-open", "--title", title, "--body-file", body, "--draft"] => {
            host::pr_open(title, body, "main", true)
        }
        [
            "pr-open",
            "--title",
            title,
            "--body-file",
            body,
            "--base",
            base,
        ] => host::pr_open(title, body, base, false),
        [
            "pr-open",
            "--title",
            title,
            "--body-file",
            body,
            "--base",
            base,
            "--draft",
        ] => host::pr_open(title, body, base, true),
        ["pr-edit", "--body-file", body] => host::pr_edit(body),
        ["pr-ready"] => host::pr_ready(),
        ["pr-wait"] => host::pr_wait(None),
        ["pr-wait", n] if is_number(n) => host::pr_wait(Some(n)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// True for an issue or pull request number.
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The repository root: the parent of this package's directory.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the repository root")
        .to_path_buf()
}

/// A `cargo` command that runs from the repository root.
fn cargo() -> Command {
    let mut command = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    command.current_dir(root());
    command
}

/// Runs a command and fails if it does not exit successfully.
fn run_checked(command: &mut Command, what: &str) -> Result<()> {
    let status = command
        .status()
        .map_err(|error| format!("could not start {what}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({status})"))
    }
}

/// Builds the boot stage and the kernel and lays them out as a bootable disk
/// in `target/esp`.
///
/// UEFI firmware boots a disk by running `EFI/BOOT/BOOTX64.EFI` from it, so
/// that is where the boot stage is copied. The kernel goes to
/// `EFI/BISMUTH/KERNEL.ELF`. With `exit_when_done`, the boot stage and the
/// kernel are both built with their `qemu-exit` features, to make
/// QEMU quit with their own exit codes: the boot stage on a failure, the
/// kernel once it runs.
fn build(exit_when_done: bool) -> Result<()> {
    let features: &[&str] = if exit_when_done { &["qemu-exit"] } else { &[] };
    copy_file(&build_boot(features)?, &boot_image())?;
    copy_file(&build_kernel(features)?, &kernel_image())
}

/// Builds the boot stage with `features` and returns where the file is.
/// Each build replaces the one before it at that place.
fn build_boot(features: &[&str]) -> Result<PathBuf> {
    let mut command = cargo();
    command.args(["build", "--package", BOOT_PACKAGE, "--target", UEFI_TARGET]);
    if !features.is_empty() {
        command.args(["--features", &features.join(",")]);
    }
    run_checked(&mut command, "cargo build")?;
    Ok(root()
        .join("target")
        .join(UEFI_TARGET)
        .join("debug")
        .join(format!("{BOOT_PACKAGE}.efi")))
}

/// Builds the kernel with `features` and returns where its lean file is (see
/// [`build_kernel_in`]).
fn build_kernel(features: &[&str]) -> Result<PathBuf> {
    build_kernel_in(&root(), features)
}

/// Builds the kernel of the repository at `root` with `features`, writes
/// its full and lean files (see [`split_kernel`]) next to the linker's
/// output, and returns where the lean file is. Each build replaces the one
/// before it at that place.
///
/// The kernel is built with [`remap_config`], so the folder it is built in
/// leaves no trace in the file.
fn build_kernel_in(root: &Path, features: &[&str]) -> Result<PathBuf> {
    let mut command = cargo();
    command.current_dir(root).args([
        "build",
        "--package",
        KERNEL_PACKAGE,
        "--target",
        KERNEL_TARGET,
        "--config",
        &remap_config(root)?,
    ]);
    if !features.is_empty() {
        command.args(["--features", &features.join(",")]);
    }
    run_checked(&mut command, "cargo build (kernel)")?;
    let linked = linked_kernel(root);
    let bytes = fs::read(&linked)
        .map_err(|error| format!("could not read {}: {error}", linked.display()))?;
    let (full, lean) = split_kernel(&bytes)?;
    for (path, bytes) in [(full_kernel(root), full), (lean_kernel(root), lean)] {
        fs::write(&path, bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    }
    Ok(lean_kernel(root))
}

/// Where cargo puts the kernel file the linker made, for the repository at
/// `root`.
fn linked_kernel(root: &Path) -> PathBuf {
    root.join("target")
        .join(KERNEL_TARGET)
        .join("debug")
        .join(KERNEL_PACKAGE)
}

/// Where [`build_kernel_in`] puts the full kernel file, kept for debugging.
fn full_kernel(root: &Path) -> PathBuf {
    linked_kernel(root).with_file_name(format!("{KERNEL_PACKAGE}.full"))
}

/// Where [`build_kernel_in`] puts the lean kernel file, the one that goes on
/// the boot disk.
fn lean_kernel(root: &Path) -> PathBuf {
    linked_kernel(root).with_file_name(format!("{KERNEL_PACKAGE}.lean"))
}

/// A `--config` value that adds `--remap-path-prefix=<root>=.` to the
/// kernel target's flags. Cargo joins it to the flags in
/// `.cargo/config.toml`, which cannot name the folder themselves. Without
/// it the debug information holds the folder the kernel was built in (as
/// the compilation directory), so the file's bytes and size change with
/// the folder.
fn remap_config(root: &Path) -> Result<String> {
    let root = root
        .to_str()
        .ok_or_else(|| format!("{} is not UTF-8", root.display()))?;
    let flag = format!("--remap-path-prefix={root}=.");
    // A TOML basic string: backslash and quote escaped, and no control
    // characters, which a folder name has no use for.
    if flag.chars().any(char::is_control) {
        return Err(format!("{root} holds a control character"));
    }
    let quoted = flag.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("target.{KERNEL_TARGET}.rustflags=[\"{quoted}\"]"))
}

/// The kernel file the linker made, `linked`, as two files: a full one with
/// every section, for debugging, and a lean one with only what a loader
/// reads. Returns `(full, lean)`.
///
/// The linker puts the file header in the first loadable segment, so the
/// offset of the section header table is loaded with the kernel. Both files
/// therefore keep that table at one offset, just after the loaded contents
/// (the file header, the program header table and every segment's bytes),
/// and are the same up to it: the full file moves every section that lies
/// after the loaded contents to after the table, the section names first;
/// the lean file keeps only the names, and marks the other moved sections
/// as taking no space in the file (gABI ch. 4, "Sections", `SHT_NOBITS`).
fn split_kernel(linked: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    bismuth_elf::Elf::parse(linked)
        .map_err(|error| format!("the ELF reader rejected the kernel: {error:?}"))?;
    // gABI ch. 5, "Program Header": `p_offset` is the eight bytes at 8 and
    // `p_filesz` the eight at 32. The reader checked the table is inside.
    let programs = get_u64(linked, 32) as usize;
    let count = usize::from(u16::from_le_bytes([linked[56], linked[57]]));
    let mut loaded = (programs + 56 * count).max(64);
    for index in 0..count {
        let at = programs + 56 * index;
        match end_in(linked, get_u64(linked, at + 8), get_u64(linked, at + 32)) {
            Some(end) => loaded = loaded.max(end),
            None => return Err(format!("program header {index} reaches past the file")),
        }
    }
    // gABI ch. 4, "ELF Header": `e_shoff` is the eight bytes at 40,
    // `e_shentsize`, `e_shnum` and `e_shstrndx` the two each at 58, 60, 62.
    let field = |at: usize| usize::from(u16::from_le_bytes([linked[at], linked[at + 1]]));
    let (sections, names) = (field(60), field(62));
    let old_table = end_in(linked, get_u64(linked, 40), 64 * sections as u64)
        .filter(|_| field(58) == 64 && names < sections)
        .ok_or("the kernel's section header table is not as the linker writes it")?
        - 64 * sections;
    let table = loaded.next_multiple_of(8);
    let mut full = linked[..loaded].to_vec();
    full.resize(table, 0);
    full.extend_from_slice(&linked[old_table..old_table + 64 * sections]);
    set_u64(&mut full, 40, table as u64);
    // gABI ch. 4, "Sections": `sh_type` is the four bytes at 4, `sh_offset`
    // the eight at 24, `sh_size` at 32 and `sh_addralign` at 48.
    let mut moved = Vec::new();
    // The moved sections lie after the loaded contents and, as the linker
    // writes them, share no bytes, so together they take at most what
    // follows. A file whose sections take more would make the full file
    // that many times larger than itself. This bounds the sections' bytes;
    // padding of up to a page before each section comes on top.
    let (room, mut taken) = (linked.len() - loaded, 0);
    for index in std::iter::once(names).chain((0..sections).filter(|&i| i != names)) {
        let header = table + 64 * index;
        let (offset, size) = (get_u64(&full, header + 24), get_u64(&full, header + 32));
        let end = end_in(linked, offset, size);
        if full[header + 4..header + 8] == SHT_NOBITS || end.is_some_and(|end| end <= loaded) {
            continue;
        }
        let Some(end) = end.filter(|_| offset as usize >= loaded) else {
            return Err(format!(
                "section {index} is partly loaded or outside the file"
            ));
        };
        // `end_in` placed the section inside the file, so `offset` fits.
        let start = offset as usize;
        taken += end - start;
        if taken > room {
            return Err(format!(
                "section {index} and the sections moved before it take more bytes than follow the loaded contents"
            ));
        }
        let at = full
            .len()
            .next_multiple_of(section_alignment(index, get_u64(&full, header + 48))?);
        full.resize(at, 0);
        full.extend_from_slice(&linked[start..end]);
        set_u64(&mut full, header + 24, at as u64);
        moved.push(index);
    }
    let names_end = table + 64 * names;
    let lean_end = if moved.first() == Some(&names) {
        (get_u64(&full, names_end + 24) + get_u64(&full, names_end + 32)) as usize
    } else {
        table + 64 * sections
    };
    let mut lean = full[..lean_end].to_vec();
    for &index in moved.iter().filter(|&&index| index != names) {
        let header = table + 64 * index;
        lean[header + 4..header + 8].copy_from_slice(&SHT_NOBITS);
    }
    Ok((full, lean))
}

/// The largest `sh_addralign` [`split_kernel`] accepts for a section it
/// moves: one page. A moved section is never loaded, so no address it is
/// read at needs more; the linker gives such sections 1 to 8. A page leaves
/// room for any linker's choice and keeps the padding before each section
/// small.
const MAX_SECTION_ALIGN: u64 = 4096;

/// The alignment section `index` asks for with its `sh_addralign`, `align`.
/// gABI ch. 4, "Sections": 0 and 1 mean none, and any other value is a
/// power of two. Refuses other values and ones above [`MAX_SECTION_ALIGN`].
fn section_alignment(index: usize, align: u64) -> Result<usize> {
    if align <= 1 {
        Ok(1)
    } else if !align.is_power_of_two() {
        Err(format!(
            "section {index} has alignment {align:#x}, which is not a power of two"
        ))
    } else if align > MAX_SECTION_ALIGN {
        Err(format!(
            "section {index} has alignment {align:#x}, more than {MAX_SECTION_ALIGN:#x}"
        ))
    } else {
        Ok(align as usize)
    }
}

/// gABI ch. 4, "Sections": the type of a section that takes no space in the
/// file, as its four little-endian bytes.
const SHT_NOBITS: [u8; 4] = 8u32.to_le_bytes();

/// The end of the `size` bytes at `offset` in `file`, if they lie inside it.
fn end_in(file: &[u8], offset: u64, size: u64) -> Option<usize> {
    let end = usize::try_from(offset.checked_add(size)?).ok()?;
    (end <= file.len()).then_some(end)
}

/// Copies `from` to `to`, creating the folder `to` goes in.
fn copy_file(from: &Path, to: &Path) -> Result<()> {
    let dir = to.parent().expect("a copy target has a folder");
    fs::create_dir_all(dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    fs::copy(from, to).map_err(|error| format!("could not copy {}: {error}", from.display()))?;
    Ok(())
}

/// Where [`build`] puts the boot image.
fn boot_image() -> PathBuf {
    root()
        .join("target")
        .join("esp")
        .join("EFI")
        .join("BOOT")
        .join("BOOTX64.EFI")
}

/// Where [`build`] puts the kernel.
fn kernel_image() -> PathBuf {
    root()
        .join("target")
        .join("esp")
        .join("EFI")
        .join("BISMUTH")
        .join("KERNEL.ELF")
}

/// Fails unless the kernel file has at least one loadable segment and passes
/// the placement rules the boot stage uses (among them, that the entry point
/// is inside an executable segment), and describes the file.
fn describe_kernel(bytes: &[u8]) -> Result<String> {
    let elf = bismuth_elf::Elf::parse(bytes)
        .map_err(|error| format!("the ELF reader rejected the kernel: {error:?}"))?;
    let mut text = format!(
        "{:?}, entry {:#x}, {} bytes\n",
        elf.file_type(),
        elf.entry(),
        bytes.len()
    );
    for segment in elf.segments() {
        let flags = segment.flags;
        text.push_str(&format!(
            "  load {:#x}: {:#x} bytes from offset {:#x}, {:#x} in memory, align {:#x}, {}{}{}\n",
            segment.address,
            segment.file_size,
            segment.offset,
            segment.memory_size,
            segment.align,
            if flags.read { "r" } else { "-" },
            if flags.write { "w" } else { "-" },
            if flags.execute { "x" } else { "-" },
        ));
    }
    if elf.segments().next().is_none() {
        return Err(format!("the kernel has no loadable segment:\n{text}"));
    }
    match place::place(&elf) {
        Ok(_) => Ok(text),
        Err(error) => Err(format!(
            "the kernel cannot be placed as linked: {error:?}\n{text}"
        )),
    }
}

/// The pages the boot stage should fill for the kernel file `bytes`, one
/// buffer per loadable segment with memory, in file order, laid out here
/// without the placement code: each segment's contents at its address's
/// place in its first page, zeros everywhere else.
fn page_images(bytes: &[u8], elf: &bismuth_elf::Elf) -> Vec<Vec<u8>> {
    let page = place::PAGE_SIZE as usize;
    let mut images = Vec::new();
    for segment in elf.segments().filter(|s| s.memory_size > 0) {
        let start = (segment.address % place::PAGE_SIZE) as usize;
        let end = start + segment.memory_size as usize;
        let mut image = vec![0u8; end.div_ceil(page) * page];
        let offset = segment.offset as usize;
        let contents = &bytes[offset..offset + segment.file_size as usize];
        image[start..start + contents.len()].copy_from_slice(contents);
        images.push(image);
    }
    images
}

/// The line the boot stage prints after copying the kernel file `bytes`:
/// the number of segments, their pages, and the 64-bit FNV-1a sum of every
/// byte of those pages in order.
fn copied_line(bytes: &[u8], elf: &bismuth_elf::Elf) -> String {
    let images = page_images(bytes, elf);
    let mut sum = place::Fnv1a::new();
    for image in &images {
        sum.add(image);
    }
    let pages: usize = images.iter().map(|image| image.len() / 4096).sum();
    format!(
        "BISMUTH KERNEL COPIED segments={} pages={pages} sum={:#x}",
        images.len(),
        sum.value()
    )
}

/// The line the boot stage prints after giving the kernel file `bytes` its
/// addresses: the same segments, pages and sum as [`copied_line`], each
/// segment's permissions from its flags, and either state of `CR0.WP`,
/// which is the firmware's and is only reported.
fn placed_line(bytes: &[u8], elf: &bismuth_elf::Elf) -> String {
    let copied = copied_line(bytes, elf);
    let counts = copied
        .strip_prefix("BISMUTH KERNEL COPIED ")
        .expect("copied_line's prefix");
    let permissions: Vec<String> = elf
        .segments()
        .filter(|s| s.memory_size > 0)
        .map(|s| {
            let write = if s.flags.write { "w" } else { "-" };
            let execute = if s.flags.execute { "x" } else { "-" };
            format!("r{write}{execute}")
        })
        .collect();
    format!(
        "BISMUTH KERNEL PLACED {counts} perms={} wp={BIT}",
        permissions.join(",")
    )
}

/// What the boot stage writes on the firmware's console once the kernel is
/// at its addresses, under the new address tables. The firmware in QEMU
/// copies its console to the serial port, so this shows that a firmware
/// service still works after the switch.
const CONSOLE_AFTER_SWITCH: &str = "Bismuth kernel addresses checked.";

/// At the end of an expected line, stands for exactly `0` or `1`.
const BIT: &str = "?";

/// The line the boot stage prints once boot services have ended, with the
/// ranges the descriptor count and the usable pages must fall in, written
/// `[<min>..=<max>]` (see [`line_matches`]).
///
/// QEMU is given 256 MiB, 65536 pages. The OVMF build this was written
/// with reports 102 descriptors and 52559 usable pages (about 205 MiB):
/// the firmware keeps the rest for its own code and data, its runtime
/// services and its ACPI tables, and the boot stage holds the kernel file,
/// its pages and its tables. 1 to 512 descriptors allows for other
/// firmware builds. 40000 to 60000 pages (about 156 to 234 MiB) leaves
/// room either way while staying below what 256 MiB minus the firmware's
/// own several MiB could free. Counting every type instead adds the
/// firmware's memory and its device ranges: 3277728 pages there. Stepping
/// by the specification's 40 bytes instead of the firmware's stride reads
/// types and page counts from other fields: 8730 pages there.
///
/// The usable count is also named `usable`, so that the kernel's line can
/// be required to report the same number for the same boot. ` bs=0` is the
/// system table's boot services pointer after the exit, which QEMU's
/// firmware clears; the specification only says it should, so this is
/// evidence that `ExitBootServices` ran, for the test only.
///
/// The range of usable pages is the machine's (`machine`): the numbers
/// above are for [`SMALL`].
fn firmware_left_line(machine: &Machine) -> String {
    let (least, most) = machine.usable;
    format!("BISMUTH FIRMWARE LEFT descriptors=[1..=512] usable=[usable:{least}..={most}] bs=0")
}

/// The machine QEMU imitates for a scenario: how much memory it is given,
/// and what the boot stage and the kernel must then report of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Machine {
    /// QEMU's `-m` argument.
    memory: &'static str,
    /// The range the usable pages must fall in.
    usable: (u64, u64),
    /// The map of physical memory's reach in MiB, its 2 MiB pages and its
    /// tables, exactly.
    reach: u64,
    blocks: u64,
    tables: u64,
    /// The range the page the kernel writes to must fall in.
    frame: (u64, u64),
    /// The range the pages of the kernel's block (its copy of the regions
    /// and the frame tracker's bitmap) must fall in: from what the fewest
    /// usable pages and 16 regions need to what every frame below the reach
    /// and 256 regions need, 16 bytes per 64 frames and 24 per region.
    block: (u64, u64),
}

/// The machine most scenarios boot: 256 MiB, all of it below 4 GiB, which
/// QEMU's firmware lists as memory from 0 to 256 MiB with nothing left out
/// at 2 MiB granularity. So the map reaches 256 MiB, holds 128 pages of
/// 2 MiB in one directory and a directory-pointer table, and the page the
/// kernel writes to lies below 256 MiB. Its reserved window at 3.5 GiB
/// and the reserved range at 1012 GiB are not memory and are left out.
const SMALL: Machine = Machine {
    memory: "256M",
    usable: (40000, 60000),
    reach: 256,
    blocks: 128,
    tables: 2,
    frame: (1, 65535),
    block: (3, 6),
};

/// A machine with memory above 4 GiB: 5 GiB, which QEMU's q35 machine
/// puts as 2 GiB from 0 and 3 GiB from 4 GiB, so the map reaches 7 GiB,
/// holds 1024 + 1536 pages of 2 MiB in five directories (gigabytes 0, 1,
/// 4, 5 and 6) and a directory-pointer table, and leaves out the 2 GiB
/// below 4 GiB, which hold no memory. The firmware keeps some of the 5 GiB;
/// the kernel writes to a page above 4 GiB.
const LARGE: Machine = Machine {
    memory: "5G",
    usable: (1_200_000, 1_310_720),
    reach: 7168,
    blocks: 2560,
    tables: 6,
    frame: (1 << 20, (7 << 18) - 1),
    block: (74, 114),
};

/// The line the boot stage prints once it has checked the map of physical
/// memory on `machine`, with the kernel file `bytes` read through it: the
/// reach, pages and tables named for the kernel's line to repeat.
fn physical_line(bytes: &[u8], elf: &bismuth_elf::Elf, machine: &Machine) -> String {
    let copied = copied_line(bytes, elf);
    let sum = copied.rsplit("sum=").next().expect("copied_line's sum");
    let Machine {
        reach,
        blocks,
        tables,
        ..
    } = machine;
    format!(
        "BISMUTH PHYSICAL MAP base=0xffff800000000000 reach=[reach:{reach}..={reach}]MiB \
         blocks=[blocks:{blocks}..={blocks}] tables=[tables:{tables}..={tables}] sum={sum}"
    )
}

/// The line the kernel prints just before its first read through the map
/// of physical memory, with the base the hand-off states.
const CHECKING_MAP: &str = "BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff800000000000";

/// The most bytes of its 64 KiB stack the kernel's proof of the map may
/// use, as its line reports them, `kernel_main`'s frame included: 24 KiB,
/// so that a change that makes the proof much deeper fails here while
/// 40 KiB of the stack are still unused. The figures measured are in
/// `snapshots/stack.txt`.
const PROOF_STACK_LIMIT: u64 = 24 * 1024;

/// The kernel's line once it has proved the map on `machine`: the same
/// pages, tables and reach as the boot stage's line, counted from its own
/// side, the page it wrote to, and how deep the proof took its stack.
fn kernel_physical_line(machine: &Machine) -> String {
    let (least, most) = machine.frame;
    format!(
        "BISMUTH KERNEL PHYSICAL MAP blocks=[=blocks] tables=[=tables] reach=[=reach]MiB \
         frame=[proof-frame:{least}..={most}] stack=[1..={PROOF_STACK_LIMIT}]"
    )
}

/// The frames the kernel's leak test allocates and frees
/// (`kernel/src/frames.rs`).
const LEAK_FRAMES: u64 = 2048;

/// The kernel's line once it has set up the frame tracker on `machine`: it
/// covers from the first usable frame above 1 MiB to the end of the last,
/// between the fewest usable pages and every page below the reach; it is
/// given exactly the boot stage's usable pages less the ones it held back
/// below 1 MiB on this fixture. The block must start at or above 1 MiB, its size
/// is in use, and the rest free. The free and in-use pages are named for
/// the leak test's line.
fn frames_line(machine: &Machine) -> String {
    let (least, _) = machine.usable;
    let most = machine.reach * 256;
    let (fewest, block) = machine.block;
    // All these fixtures have usable low memory. Its exact size depends
    // on the firmware, but at most one MiB of pages can be held back.
    let max_held = 0x10_0000 / place::PAGE_SIZE;
    format!(
        "BISMUTH KERNEL FRAMES covered=[{least}..={most}] held=[held:1..={max_held}] \
         usable=[=usable-held] free=[free:{}..={most}] in-use=[inuse:{fewest}..={block}] \
         bitmap=[hex>=100000]",
        least - max_held - block
    )
}

/// The frames the kernel takes from its tracker for its own top-level
/// table: one, since it reuses the boot stage's lower tables for the map
/// and its own image (`kernel/src/space.rs`).
const ROOT_FRAMES: u64 = 1;
/// The frames its first device mapping takes: a directory-pointer table, a
/// directory and a last-level table under the empty top-level entry 257,
/// for the one page of the local interrupt controller.
const DEVICE_FRAMES: u64 = 3;
/// The frames the tracker has in use after both, beyond its block.
const TABLE_FRAMES_TAKEN: u64 = ROOT_FRAMES + DEVICE_FRAMES;
/// How many addresses the kernel looks up on both sides of the switch
/// (`space::POINTS`).
const SWITCH_POINTS: u64 = 35;

/// The kernel's line once it runs on its own top-level table: the table
/// anywhere, from one to all 256 of the lower half's entries dropped
/// (QEMU's firmware maps the lower half; how many entries depends on its
/// build), every point looked up, and one frame taken. No entry of the
/// kernel's half is dropped: one besides 256 and 511 is refused with an
/// error line instead, so this line holds that figure to zero.
fn space_line() -> String {
    format!(
        "BISMUTH KERNEL ADDRESS SPACE root=[hex] dropped=[1..=256] checked={SWITCH_POINTS} \
         frames={ROOT_FRAMES}"
    )
}

/// The kernel's line once it has mapped the local interrupt controller at
/// the address the ACPI line gives, at the start of the device area, and
/// read its version register: what QEMU's controller holds, version 0x14
/// with six local vector table entries, as a read of it showed; the page
/// attribute table as the processor starts with it; three table frames;
/// and the frames in use: the block of the frames line and every table
/// frame taken.
fn device_line() -> String {
    format!(
        "BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000 register=0x50014 \
         version=0x14 entries=6 pat=0x7040600070406 frames={DEVICE_FRAMES} \
         in-use=[=inuse+{TABLE_FRAMES_TAKEN}]"
    )
}

/// The leak test's line, run once the tables have taken their frames: the
/// free pages before and after are the ones the frames line reported less
/// those frames, less the test's frames while they are allocated, a
/// recount of the bitmap afterwards agrees, and the pages in use are the
/// block and the table frames.
fn leak_line() -> String {
    let taken = TABLE_FRAMES_TAKEN;
    format!(
        "BISMUTH KERNEL LEAK TEST frames={LEAK_FRAMES} before=[=free-{taken}] \
         during=[=free-{}] after=[=free-{taken}] in-use=[=inuse+{taken}] \
         recount=[=free-{taken}]",
        LEAK_FRAMES + taken
    )
}

/// The display mode QEMU's firmware sets on its standard VGA device and
/// reports through the Graphics Output Protocol: 1280 by 800 (QEMU's
/// `xres` and `yres` for the device), blue-green-red (format 1), no padding
/// at the end of a line, and a frame buffer at the device's memory
/// (`0x80000000`, its first address register) of exactly the mode's size
/// (the device has 16 MiB; the firmware reports what the mode uses).
const QEMU_WIDTH: u32 = 1280;
const QEMU_HEIGHT: u32 = 800;
const QEMU_FRAME_BUFFER: u64 = 0x8000_0000;
const QEMU_FRAME_BUFFER_SIZE: u64 = QEMU_WIDTH as u64 * QEMU_HEIGHT as u64 * 4;

/// The line the boot stage prints once it has read the display mode, with
/// the resolution named for the kernel's line. The mode's number and how
/// many there are depend on the firmware build (QEMU's reports mode 0 of
/// 30).
fn display_line() -> String {
    format!(
        "BISMUTH DISPLAY mode=[0..=1000] of [1..=1000] width=[width:{QEMU_WIDTH}..={QEMU_WIDTH}] \
         height=[height:{QEMU_HEIGHT}..={QEMU_HEIGHT}] format=1 per-line={QEMU_WIDTH} \
         masks=0x0,0x0,0x0,0x0 base={QEMU_FRAME_BUFFER:#x} size={QEMU_FRAME_BUFFER_SIZE}"
    )
}

/// The start of the device area, where the kernel's device mappings go
/// (`kernel/src/space.rs`).
const DEVICE_BASE: u64 = 0xFFFF_8080_0000_0000;
/// What one page of registers takes of the device area: the local
/// interrupt controller's, the I/O interrupt controller's and the HPET's
/// each take one.
const REGISTER_PAGE: u64 = 0x1000;
/// What each PCI bus walked takes of the device area: its whole
/// configuration space, 1 MiB (`kernel/src/pci.rs`, `BUS_BYTES`).
const PCI_BUS_BYTES: u64 = 1 << 20;

/// How much of the device area is handed out when the kernel maps the
/// frame buffer: the local interrupt controller's page, the I/O interrupt
/// controller's, the HPET's on a machine that has one (`hpet`), then the
/// `buses` PCI buses the walk mapped, in the order `kernel/src/main.rs`
/// takes those steps.
fn device_area_before_screen(hpet: bool, buses: u64) -> u64 {
    REGISTER_PAGE * (2 + u64::from(hpet)) + PCI_BUS_BYTES * buses
}

/// The kernel's line once the screen is in use, with `before` bytes of the
/// device area handed out before it and `taken` table frames taken beyond
/// the frames line's block (the PCI walk's in-use): the same resolution as
/// the boot stage's line, the format, the scale and cells
/// `kernel/src/screen.rs` picks for it, the frame buffer mapped where the
/// device area stands after the earlier mappings, the table frames that
/// place calls for, and the frames in use: the block, the tables taken
/// before and these. Every byte the kernel printed before fits the buffer
/// it keeps for the screen.
fn screen_line(before: u64, taken: u64) -> String {
    let scale = kernel_screen::scale_for(QEMU_WIDTH, QEMU_HEIGHT);
    let (columns, rows) = (QEMU_WIDTH / (8 * scale), QEMU_HEIGHT / (16 * scale));
    let at = DEVICE_BASE + before;
    let frames = kernel_screen::table_frames(DEVICE_BASE, at, QEMU_FRAME_BUFFER_SIZE);
    format!(
        "BISMUTH KERNEL SCREEN width=[=width] height=[=height] format=bgr scale={scale} \
         cells={columns}x{rows} fb={QEMU_FRAME_BUFFER:#x} at={at:#x} frames={frames} \
         in-use=[=inuse+{}] replayed=[1..={}] lost=0",
        taken + frames,
        kernel_screen::EARLY_BYTES
    )
}

/// The screen line of a normal boot on QEMU's default machine: after the
/// HPET's page and the one bus the walk maps there, which takes no table
/// frame (`pci_lines(&DEFAULT_FUNCTIONS, 1, 0)`).
fn default_screen_line() -> String {
    screen_line(device_area_before_screen(true, 1), TABLE_FRAMES_TAKEN)
}

/// The kernel's line when the boot stage found no display.
const NO_SCREEN: &str = "BISMUTH KERNEL SCREEN none: the hand-off gives no display";

/// The most bytes of its stack the kernel's walk of the PCI buses may use,
/// as its line reports them, `kernel_main`'s frame included: 32 KiB, so
/// that a change that makes the walk much deeper fails here while half the
/// stack is unused. The figures measured are in `snapshots/stack.txt`.
const WALK_STACK_LIMIT: u64 = 32 * 1024;

/// The functions QEMU's q35 machine has as the boot test runs it, as the
/// kernel's lines give them: what QEMU's monitor lists for it (`info pci`):
/// the host bridge, the display adapter, and the LPC (ISA) bridge with its
/// SATA (AHCI) and SMBus functions. Where each is, its IDs, class, header
/// type and which address registers it has, of what kind, are the
/// machine's and exact; the addresses in them are the firmware's choice,
/// and any.
const DEFAULT_FUNCTIONS: [&str; 5] = [
    "0000:00:00.0 vendor=0x8086 device=0x29c0 class=0x060000 header=0x00",
    "0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 bar0=m32p:[hex] \
     bar2=m32:[hex]",
    "0000:00:1f.0 vendor=0x8086 device=0x2918 class=0x060100 header=0x80",
    "0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 header=0x80 bar4=io:[hex] \
     bar5=m32:[hex]",
    "0000:00:1f.3 vendor=0x8086 device=0x2930 class=0x0c0500 header=0x80 bar4=io:[hex]",
];

/// The kernel's lines for its walk of the PCI buses of a q35 machine: its
/// one MCFG entry, QEMU's (segment 0, buses 0 to 255 from `0xE0000000`),
/// then `functions` in the order the walk finds them, each a function's
/// line or, starting `HOST `, the line for another host bridge, then its
/// line with the buses walked, the functions found, none skipped, the
/// other host bridges, the table frames the buses' mappings took, and the
/// frames in use after it, held to the frames line's: the block, every
/// table frame before and these.
fn pci_lines(functions: &[&str], buses: u64, frames: u64) -> Vec<String> {
    let mut lines =
        vec!["BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff".to_string()];
    lines.extend(functions.iter().map(|f| format!("BISMUTH KERNEL PCI {f}")));
    let hosts = functions.iter().filter(|f| f.starts_with("HOST ")).count();
    lines.push(format!(
        "BISMUTH KERNEL PCI WALK entries=1 buses={buses} functions={} skipped=0 hosts={hosts} \
         frames={frames} in-use=[=inuse+{}] stack=[1..={WALK_STACK_LIMIT}]",
        functions.len() - hosts,
        TABLE_FRAMES_TAKEN + frames
    ));
    lines
}

/// `scenario` with the kernel's frames, address space, device and leak
/// test lines on `machine`, then its interrupt controller and timer lines
/// with the HPET, then its walk of the PCI buses of QEMU's default machine,
/// then its screen line, just before its last line.
fn with_frames(mut scenario: Scenario, machine: &Machine) -> Scenario {
    let last = scenario.lines.len().saturating_sub(1);
    scenario.lines.splice(
        last..last,
        [
            frames_line(machine),
            space_line(),
            device_line(),
            leak_line(),
        ]
        .into_iter()
        .chain(timer_lines(Reference::Hpet))
        .chain(pci_lines(&DEFAULT_FUNCTIONS, 1, 0))
        .chain([NO_NVME.to_string()])
        .chain([default_screen_line()]),
    );
    scenario
}

/// The kernel's line after its walk when the walk kept no NVMe controller
/// (`kernel/src/nvme.rs`).
const NO_NVME: &str =
    "BISMUTH KERNEL NVME none: no function of class 01 08 02 among those the PCI walk kept";

/// The kernel's line once it has taken QEMU's NVMe controller from the
/// firmware (`kernel/src/nvme.rs`): found enabled and ready, CC written,
/// then disabled and not ready, without fatal status, and its bus
/// mastering, which the firmware left on, off, the command register then
/// reading 3 (I/O and memory decoding). The wait is held only to the
/// controller's own bound, CAP.TO's 7.5 s, which the kernel enforces
/// itself, since how long it takes under QEMU depends on the host; and
/// from below at 1 us, which any clock that moves at all between the
/// wait's first reading and its first turn gives (the HPET's 10 ns ticks,
/// on this machine), so that a clock that does not move fails.
const NVME_RESET: &str = "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 \
                          wrote=1 enabled=0 ready=0 fatal=0 waited=[1..=7500000]us \
                          was-master=1 master=0 command=0x3";

/// What QEMU's NVMe controller's first address register decodes: 16 KiB,
/// as its monitor gives it (`info pci`: `BAR0: 64 bit memory at
/// 0xc000000000 [0xc000003fff]`, `nvme/tests/data/qemu-registers.md`).
const QEMU_NVME_BYTES: u64 = 0x4000;

/// `scenario` with the kernel's NVMe line in place of its none line: QEMU's
/// controller at 00:05.0, its first address register sized as its monitor
/// says, and its registers as the capture stored with the NVMe library
/// gives them (`nvme/tests/data/qemu-registers.md`: version 1.4.0, CAP
/// `0x00400820_0F0107FF`), its mapping placed after the buses walked and
/// taking the table frames its place in the device area calls for (none on
/// the machines the boot test runs); then its screen line following from that,
/// the frame buffer mapped after the controller's 16 KiB. `hpet`, `buses`
/// and `frames` are as for [`with_walk`].
fn with_nvme(scenario: &mut Scenario, hpet: bool, buses: u64, frames: u64) -> Result<()> {
    let line = line_starting(scenario, "BISMUTH KERNEL NVME ")?;
    let before = device_area_before_screen(hpet, buses);
    let at = DEVICE_BASE + before;
    let taken = kernel_screen::table_frames(DEVICE_BASE, at, QEMU_NVME_BYTES);
    let in_use = TABLE_FRAMES_TAKEN + frames + taken;
    scenario.lines[line] = format!(
        "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:[hex] size={QEMU_NVME_BYTES:#x} \
         version=1.4.0 entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 \
         enabled=1 ready=1 fatal=0 frames={taken} in-use=[=inuse+{in_use}]"
    );
    scenario.lines.insert(line + 1, NVME_RESET.to_string());
    let in_use = in_use + NVME_ADMIN_FRAMES;
    scenario.lines.insert(line + 2, nvme_enable_line(in_use));
    scenario.lines.insert(line + 3, NVME_IDENTIFY.to_string());
    let in_use = in_use + NVME_IO_FRAMES;
    for (at, read) in read_lines(in_use, Table::Primary).into_iter().enumerate() {
        scenario.lines.insert(line + 4 + at, read);
    }
    let screen = line_starting(scenario, "BISMUTH KERNEL SCREEN ")?;
    scenario.lines[screen] = screen_line(before + QEMU_NVME_BYTES, in_use);
    Ok(())
}

/// The frames the NVMe driver keeps for good once it has brought the
/// controller up: its admin submission queue, its admin completion queue
/// and the buffer of its Identify data (`kernel/src/storage.rs`).
const NVME_ADMIN_FRAMES: u64 = 3;

/// The kernel's line once QEMU's controller is enabled with the kernel's
/// admin queues (`kernel/src/nvme.rs`): MSI and MSI-X each absent or off,
/// which is all the kernel requires (QEMU 11.1.0's controller has MSI-X,
/// off as the firmware leaves it, and no MSI; what another QEMU version
/// lists was not established, so either is allowed); the three frames
/// anywhere the tracker
/// gives them; AQA with 64 submission and 256 completion entries; the
/// command register with bus mastering and Interrupt Disable on besides
/// decoding; CC with 64- and 16-byte entries, 4 KiB pages, round robin,
/// the NVM command set and EN; ready, no fatal status; the wait for ready
/// held only to CAP.TO's 7.5 s, which the kernel enforces itself, as the
/// reset's is; and the frames in use with the three taken.
fn nvme_enable_line(in_use: u64) -> String {
    format!(
        "BISMUTH KERNEL NVME ENABLE 0000:00:05.0 msi=[none|0] msix=[none|0] asq=[hex] acq=[hex] data=[hex] \
         aqa=0xff003f command=0x407 cc=0x460001 ready=1 fatal=0 waited=[1..=7500000]us \
         in-use=[=inuse+{in_use}]"
    )
}

/// What QEMU's controller says of itself (`kernel/src/nvme.rs`), held only
/// to what does not depend on which QEMU runs the test: the model and the
/// firmware revision as any printable string that fits their fields (40
/// and 8 bytes), since QEMU's defaults for them (its model string, its own
/// version) differ by version and the CI's QEMU (Ubuntu 24.04's 8.2.2) is
/// not the 11.1.0 this was written against; the serial exactly, as the
/// test gives it on the command line (`serial=bismuth0`); the namespaces
/// (NN) as at least 1, since one namespace is attached and QEMU's NN is
/// documented in neither version; the largest transfer exactly, MDTS 7 of
/// 4 KiB pages, 512 KiB, since the test gives `mdts=7` on the command line
/// too (a parameter QEMU 8.2.2's and 11.1.0's documentation both list) and
/// the controller's line holds its pages from 4 KiB; the wait for the
/// completion held only to the bound the kernel enforces, CAP.TO's 7.5 s;
/// and the state it is left in. `docs/kernel.md`, "Reaching a device",
/// has what QEMU 11.1.0 gave.
const NVME_IDENTIFY: &str = "BISMUTH KERNEL NVME IDENTIFY 0000:00:05.0 model=[str:40] \
                             serial=\"bismuth0\" firmware=[str:8] replaced=0 \
                             namespaces=[1..=4294967295] \
                             max-transfer=524288 waited=[1..=7500000]us left=enabled";

/// The frames the NVMe driver keeps for good once it has made its I/O
/// queue pair: its submission queue, its completion queue and the buffer
/// its reads go to (`kernel/src/storage.rs`).
const NVME_IO_FRAMES: u64 = 3;

/// What the disk image the controller is given holds (`gpt_image`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table {
    /// The table as written.
    Primary,
    /// The table with its primary header's checksum wrong.
    Backup,
    /// Nothing: 1 MiB of zeros.
    Blank,
}

/// The kernel's lines from its first read of QEMU's controller's disk
/// (`kernel/src/disk.rs`), with `in_use` frames in use once its I/O queues'
/// frames are taken. Held exactly where the kernel or the image decides:
/// the blocks, 2048 of 512 bytes, as the image's 1 MiB and the
/// `logical_block_size=512` the test gives QEMU make them; the queues'
/// entries, the kernel's from CAP; the table and its partitions, the
/// image's (`gpt_image`); the Read commands, eleven for a sound table (block
/// 0, the primary header, the backup header and four reads of a page for
/// each 16 KiB array), seven when the backup is used (block 0, the primary
/// header, the backup's header and array) and one for a blank disk. Held to
/// a range where the value is QEMU's own: the namespace's identifier (the
/// first active one), its capacity (NCAP, at most its size) and the queues
/// it grants (Number of Queues, at least one each); and the addresses, as
/// anywhere.
fn read_lines(in_use: u64, table: Table) -> Vec<String> {
    let mut lines = vec![
        format!(
            "BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=[1..=4294967293] blocks={} \
             capacity=[1..={}] block={}",
            gpt_image::BLOCKS,
            gpt_image::BLOCKS,
            gpt_image::BLOCK_BYTES
        ),
        format!(
            "BISMUTH KERNEL NVME IO 0000:00:05.0 granted=[1..=65535],[1..=65535] sq=[hex] \
             cq=[hex] data=[hex] entries=64,256 in-use=[=inuse+{in_use}]"
        ),
    ];
    let table_line = |copy: &str, primary: &str| {
        format!(
            "BISMUTH KERNEL GPT 0000:00:05.0 copy={copy} mbr=protective disk={} entries={} \
             used={} primary={primary} backup=ok",
            gpt_image::DISK.text(),
            gpt_image::ENTRIES,
            gpt_image::PARTITIONS.len()
        )
    };
    let reads = match table {
        Table::Primary => {
            lines.push(table_line("primary", "ok"));
            11
        }
        Table::Backup => {
            lines.push(table_line("backup", "header-checksum"));
            7
        }
        Table::Blank => {
            lines.push("BISMUTH KERNEL GPT 0000:00:05.0 none: block 0 is blank".to_string());
            1
        }
    };
    if table != Table::Blank {
        for p in &gpt_image::PARTITIONS {
            lines.push(format!(
                "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index={} type={} first={} last={} \
                 name=\"{}\"",
                p.index,
                p.type_guid.text(),
                p.first,
                p.last,
                gpt_image::shown(p.name)
            ));
        }
    }
    lines.push(format!(
        "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads={reads} kept={}; left enabled with its \
         admin queues and I/O queue pair 1, nothing outstanding",
        NVME_ADMIN_FRAMES + NVME_IO_FRAMES
    ));
    lines
}

/// The legacy controllers' line on QEMU's machines, which have them
/// (`pic=1`): moved to vector 32 and both masks read back all ones.
const PIC_LINE: &str = "BISMUTH KERNEL PIC base=0x20 masks=0xff,0xff";

/// The local interrupt controller's line once it is set up, as QEMU's
/// reads back: the first processor's ID 0; `IA32_APIC_BASE` enabled, the
/// bootstrap processor, xAPIC, at the ACPI line's address; the spurious
/// vector 255 with the software enable; the timer on vector 48, one-shot
/// and masked; LINT0 ExtINT, masked; LINT1 the NMI QEMU's MADT puts there,
/// edge and active high; the error entry on vector 49, masked; no error;
/// the two other entries QEMU's six-entry controller has (performance
/// counters, thermal sensor) masked; and the kernel's own `int 255` come
/// back once through the returning path.
const LAPIC_LINE: &str = "BISMUTH KERNEL LAPIC id=0 msr=0xfee00900 spurious=0x1ff timer=0x10030 \
                          lint0=0x10700 lint1=0x400 error=0x10031 esr=0x0 others=2 returned=1";

/// QEMU's one I/O interrupt controller: at its usual address, for global
/// interrupts from 0, version 20h with 24 inputs, as QEMU's reads, every
/// one read back masked.
const IOAPIC_LINE: &str = "BISMUTH KERNEL IOAPIC id=0 at=0xfec00000 gsi=0 version=0x20 \
                           inputs=[inputs:1..=120] masked=[=inputs]";

/// The reference clock the kernel measures its timer against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reference {
    /// The HPET QEMU's q35 machine has unless told otherwise.
    Hpet,
    /// The interval timer's channel 2, on a machine without an HPET.
    Pit,
}

/// The rate QEMU's local timer counts at with the kernel's divisor of 16,
/// against a nominal 1 GHz divided by 16; the measured rates are in
/// `docs/kernel.md`, "Calibrating the timer" (up to 63,372,147 Hz, 1.4%
/// above it).
const QEMU_TIMER_HZ: u64 = 62_500_000;
/// How far the measured rate may be from it, in percent either way.
const TIMER_RATE_PERCENT: u64 = 5;
/// The most measurements the kernel's calibration takes; it takes at
/// least two, since one alone cannot agree with another
/// (`kernel/src/timing.rs`). Whether two agreed is not held to: with none
/// agreeing the kernel reports their median, still held to the rate above.
const TIMER_MEASUREMENTS: u64 = 5;
/// The rate the kernel asks its periodic timer for and the ticks it lets
/// arrive (`kernel/src/timing.rs`).
const TIMER_ASKED_HZ: u64 = 100;
const TIMER_TICKS: u64 = 10;
/// The least their time may be, in percent of `TIMER_TICKS` periods: the
/// kernel's own floor, below which it refuses with an error line.
const TIMER_LEAST_PERCENT: u64 = 70;
/// The most their time may be, in microseconds: 2 s, twenty times their
/// 100 ms. Under QEMU without acceleration the ticks arrive when the host
/// gets round to them, so this is only there to catch a figure gone wild;
/// a loaded host has been seen to stretch them to 170 ms.
const TIMER_ELAPSED_MOST_US: u64 = 2_000_000;
/// The HPET's and the interval timer's times over the kernel's comparison
/// of the two, in nanoseconds: at least the stretch's 10 ms, at most 1 s,
/// however long a loaded host makes it last (`docs/kernel.md`,
/// "Calibrating the timer").
const CLOCK_CHECK_NS: (u64, u64) = (9_900_000, 1_000_000_000);
/// The most bytes of its stack the kernel may use from the calibration to
/// the last tick, interrupts included, counted from the stack's top as the
/// proof's figure is: 16 KiB, a quarter of the stack, so that a step that
/// grows much deeper fails here. The figures measured are in
/// `snapshots/stack.txt`.
const TIMER_STACK_LIMIT: u64 = 16 * 1024;

/// The clock line and the timer line with `reference`: the HPET at its
/// usual address with QEMU's 10 ns period, a 64-bit counter and its
/// counter started by the kernel, since QEMU's firmware leaves it halted,
/// its three timers' interrupts turned off, and checked against the
/// interval timer within the kernel's attempts; or the interval timer,
/// with nothing to check it against. Then the timer's measured rate and
/// its periodic count held to the rate above, how many measurements it
/// took and how many were set aside, any count in range, and whether two
/// agreed, either way; the rate asked and exactly
/// the ticks asked, their time held from below to the kernel's floor and
/// from above only loosely, and the stack.
fn timer_lines(reference: Reference) -> [String; 5] {
    let (least_ns, most_ns) = CLOCK_CHECK_NS;
    let (clock, name) = match reference {
        Reference::Hpet => (
            format!(
                "BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64 started=1 \
                 timers=3 checked=[1..=3] hpet=[{least_ns}..={most_ns}]ns \
                 pit=[{least_ns}..={most_ns}]ns"
            ),
            "hpet",
        ),
        Reference::Pit => (
            "BISMUTH KERNEL CLOCK pit channel=2 checked=0".to_string(),
            "pit",
        ),
    };
    let within =
        |value: u64, percent: u64| (value - value / 100 * percent, value + value / 100 * percent);
    let (low, high) = within(QEMU_TIMER_HZ, TIMER_RATE_PERCENT);
    let exact = TIMER_TICKS * 1_000_000 / TIMER_ASKED_HZ;
    let shortest = exact / 100 * TIMER_LEAST_PERCENT;
    let longest = TIMER_ELAPSED_MOST_US;
    [
        PIC_LINE.to_string(),
        LAPIC_LINE.to_string(),
        IOAPIC_LINE.to_string(),
        clock,
        format!(
            "BISMUTH KERNEL TIMER clock={name} lapic=[{low}..={high}] \
             measured=[2..={TIMER_MEASUREMENTS}] wide=[0..={TIMER_MEASUREMENTS}] \
             agreed=[0..=1] divide=16 asked={TIMER_ASKED_HZ} count=[{}..={}] ticks={TIMER_TICKS} \
             elapsed=[{shortest}..={longest}]us stack=[1..={TIMER_STACK_LIMIT}]",
            low / TIMER_ASKED_HZ,
            high / TIMER_ASKED_HZ
        ),
    ]
}

/// Numbers an expected line has named, for later lines of the same boot.
type Named = Vec<(String, u64)>;

/// Whether `printed` is the expected line `expected`, with no named
/// numbers known (see [`line_matches_named`]).
#[cfg(test)]
fn line_matches(expected: &str, printed: &str) -> bool {
    line_matches_named(expected, printed, &mut Named::new())
}

/// Whether `printed` is the expected line `expected`. An expected line
/// ending in [`BIT`] matches only `0` or `1` there; a `[<min>..=<max>]` in
/// one matches a decimal number in that range, and `[<name>:<min>..=<max>]`
/// also records the number in `named` under `name` if the whole line
/// matches; `[=<name>]` matches only the number recorded under `name`
/// (earlier on this line if it was, else on an earlier line),
/// `[=<name>+<n>]` only that number plus `n` and `[=<name>-<n>]` only that
/// number less `n`, where `n` is a decimal number or the name of a number
/// recorded on an earlier line or earlier on this one; `[hex]` matches `0x` and
/// every lowercase hexadecimal digit that follows, so it cannot be
/// followed directly by text that starts with such a digit. `[hex>=<min>]`
/// also requires the address to fit in a u64 and meet the hexadecimal
/// lower bound. `[str:<n>]`
/// matches a double-quoted string of at most `n` printable ASCII bytes
/// (20h to 7Eh) without a double quote inside; and `[<a>|<b>|...]` matches
/// one of the texts given, the longest that fits tried first and no other
/// tried after it.
/// Everything else must be the same.
fn line_matches_named(expected: &str, printed: &str, named: &mut Named) -> bool {
    let mut found = Vec::new();
    let (mut expected, mut printed) = (expected, printed);
    while let Some(open) = expected.find('[') {
        let (literal, range) = expected.split_at(open);
        let Some(after) = printed.strip_prefix(literal) else {
            return false;
        };
        let Some((bounds, rest)) = range[1..].split_once(']') else {
            return false;
        };
        // `[str:<n>]`: a double-quoted string of at most `n` bytes, each a
        // printable ASCII byte but the double quote (20h to 7Eh), for text
        // a device gives that the test cannot know, as the kernel prints it.
        if let Some(length) = bounds.strip_prefix("str:") {
            let Ok(most) = length.parse::<usize>() else {
                return false;
            };
            let Some(inside) = after.strip_prefix('"') else {
                return false;
            };
            let text = inside.len()
                - inside
                    .trim_start_matches(|c: char| (' '..='~').contains(&c) && c != '"')
                    .len();
            let Some(left) = inside[text..].strip_prefix('"') else {
                return false;
            };
            if text > most {
                return false;
            }
            (expected, printed) = (rest, left);
            continue;
        }
        // `[<a>|<b>|...]`: one of the texts given, the longest tried first,
        // for a value the test allows a choice of.
        if bounds.contains('|') {
            let mut choices: Vec<&str> = bounds.split('|').filter(|c| !c.is_empty()).collect();
            choices.sort_by_key(|choice| std::cmp::Reverse(choice.len()));
            let Some(left) = choices.iter().find_map(|choice| after.strip_prefix(choice)) else {
                return false;
            };
            (expected, printed) = (rest, left);
            continue;
        }
        // `[hex]`: `0x` and one or more lowercase hexadecimal digits, for
        // an address the test cannot know.
        let hex_min = bounds.strip_prefix("hex>=");
        if bounds == "hex" || hex_min.is_some() {
            let Some(hex) = after.strip_prefix("0x") else {
                return false;
            };
            let digits = hex.len()
                - hex
                    .trim_start_matches(|c: char| c.is_ascii_digit() || ('a'..='f').contains(&c))
                    .len();
            if digits == 0 {
                return false;
            }
            if let Some(min) = hex_min {
                let (Ok(value), Ok(min)) = (
                    u64::from_str_radix(&hex[..digits], 16),
                    u64::from_str_radix(min, 16),
                ) else {
                    return false;
                };
                if value < min {
                    return false;
                }
            }
            (expected, printed) = (rest, &hex[digits..]);
            continue;
        }
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let Ok(value) = after[..digits].parse::<u64>() else {
            return false;
        };
        let good = if let Some(name) = bounds.strip_prefix('=') {
            // `[=<name>+<n>]`: the recorded number plus `n`; `[=<name>-<n>]`
            // less `n`. `n` may also be a name recorded before, on an
            // earlier line or earlier on this one.
            let (name, plus, minus) = match name.split_once(['+', '-']) {
                // A complete captured name, such as proof-frame, is a reference itself.
                Some(_) if found.iter().chain(named.iter()).any(|(key, _)| key == name) => {
                    (name, 0, 0)
                }
                Some((short, n)) => {
                    // This line's first, then the latest of earlier lines'.
                    let known = found
                        .iter()
                        .chain(named.iter().rev())
                        .find(|(known, _)| known == n);
                    match (n.parse::<u64>().ok(), known) {
                        (Some(n), _) | (None, Some(&(_, n))) if name.contains('+') => (short, n, 0),
                        (Some(n), _) | (None, Some(&(_, n))) => (short, 0, n),
                        (None, None) => return false,
                    }
                }
                None => (name, 0, 0),
            };
            let wanted = |number: &u64| {
                number.checked_add(plus).and_then(|n| n.checked_sub(minus)) == Some(value)
            };
            // A name recorded earlier on this line stands for this line's
            // number alone; otherwise any earlier line's.
            match found.iter().rev().find(|(known, _)| known == name) {
                Some((_, number)) => wanted(number),
                None => named
                    .iter()
                    .any(|(known, number)| known == name && wanted(number)),
            }
        } else {
            let (name, bounds) = bounds.split_once(':').unwrap_or(("", bounds));
            let Some((Ok(min), Ok(max))) = bounds
                .split_once("..=")
                .map(|(min, max)| (min.parse::<u64>(), max.parse::<u64>()))
            else {
                return false;
            };
            if !name.is_empty() {
                found.push((name.to_string(), value));
            }
            (min..=max).contains(&value)
        };
        if !good {
            return false;
        }
        (expected, printed) = (rest, &after[digits..]);
    }
    let matched = if let Some(start) = expected.strip_suffix(BIT) {
        printed
            .strip_prefix(start)
            .is_some_and(|rest| rest == "0" || rest == "1")
    } else {
        printed == expected
    };
    if matched {
        named.extend(found);
    }
    matched
}

/// The kernel's line once it has read the ACPI tables of QEMU's q35
/// machine with `processors` processors: one local APIC entry each, enabled;
/// the local APIC at its architectural address and one I/O APIC at its
/// usual one; the five interrupt source overrides QEMU lists (`acpi/src/tests.rs`
/// reads them); and the legacy controllers. QEMU's MADT is revision 3, below
/// the one where "online capable" means something, so `more` is 0. It has
/// no x2APIC NMI entries. Its XSDT lists six tables, five without the HPET,
/// every one read. Then how deep the reading took the stack.
fn acpi_line(processors: u32) -> String {
    format!(
        "BISMUTH KERNEL ACPI processors={processors} more=0 lapic=0xfee00000 ioapics=1 \
         ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=[acpi_tables:1..=64] \
         read=[=acpi_tables] skipped=0 stack=[1..={ACPI_STACK_LIMIT}]"
    )
}

/// The most bytes of its stack the kernel's reading of the ACPI tables may
/// use, as its line reports them, `kernel_main`'s frame and the 4 KiB
/// bitmap of x2APIC IDs the processor count checks included: 24 KiB, so
/// that a change that makes the reading much deeper fails here while
/// 40 KiB of the stack are still unused. The figures measured are in
/// `snapshots/stack.txt`.
const ACPI_STACK_LIMIT: u64 = 24 * 1024;

/// `scenario` with the kernel's ACPI line for `processors` processors just
/// before its last line.
fn with_acpi(mut scenario: Scenario, processors: u32) -> Scenario {
    let last = scenario.lines.len().saturating_sub(1);
    scenario.lines.insert(last, acpi_line(processors));
    scenario
}

/// The line the boot stage prints on the serial port just before it jumps
/// to the kernel file `elf`'s entry point on the kernel's stack.
fn jump_line(elf: &bismuth_elf::Elf) -> String {
    format!(
        "BISMUTH KERNEL JUMP entry={:#x} stack={:#x} handoff={:#x}",
        elf.entry(),
        place::STACK_TOP,
        place::HANDOFF_ADDRESS
    )
}

/// The line the kernel prints once it has read the hand-off structure for
/// the kernel file `bytes`. The regions are a range: the OVMF build this
/// was written with lists 102 descriptors, which merge to 41 regions; 16
/// to 256 allows for other builds, while a list merged into a handful of
/// regions falls outside. The usable pages
/// must be the boot stage's count for the same boot, made by different
/// code from the same map. The kernel's own pages are computed here: the
/// segments' pages as [`page_images`] lays them out, the stack's pages and
/// the block of table frames, which also holds the map of physical
/// memory's tables: the number the boot stage's map line names `tables`.
fn memory_line(bytes: &[u8], elf: &bismuth_elf::Elf) -> String {
    let pages: u64 = page_images(bytes, elf)
        .iter()
        .map(|image| (image.len() / 4096) as u64)
        .sum();
    format!(
        "BISMUTH KERNEL MEMORY regions=[16..=256] usable=[=usable] kernel=[=tables+{}]",
        pages + place::STACK_PAGES + place::TABLE_FRAMES
    )
}

/// A boot of the kernel file `kernel` that gets as far as the jump: the
/// `FILE OK`, `COPIED`, `PLACED`, physical map and console lines, the
/// `FIRMWARE LEFT` line, then the `JUMP` line, then the kernel's tables
/// line, its `MEMORY` line, its physical map line and `last` from the
/// kernel, and QEMU exiting with `exit_code`, on the [`SMALL`] machine.
fn started(name: &'static str, kernel: &[u8], last: &str, exit_code: i32) -> Result<Scenario> {
    started_on(name, kernel, last, exit_code, &SMALL)
}

/// [`started`] on the machine `machine`.
fn started_on(
    name: &'static str,
    kernel: &[u8],
    last: &str,
    exit_code: i32,
    machine: &Machine,
) -> Result<Scenario> {
    let elf = bismuth_elf::Elf::parse(kernel)
        .map_err(|error| format!("the ELF reader rejected the {name} kernel: {error:?}"))?;
    let ok = format!(
        "BISMUTH KERNEL FILE OK entry={:#x} segments={} bytes={}",
        elf.entry(),
        elf.segments().count(),
        kernel.len()
    );
    let mut scenario = Scenario::new(name, Some(kernel), ok, exit_code);
    scenario.memory = machine.memory;
    scenario.lines.extend([
        copied_line(kernel, &elf),
        placed_line(kernel, &elf),
        physical_line(kernel, &elf, machine),
        CONSOLE_AFTER_SWITCH.to_string(),
        display_line(),
        firmware_left_line(machine),
        jump_line(&elf),
        TABLES_MARKER.to_string(),
        memory_line(kernel, &elf),
        CHECKING_MAP.to_string(),
        kernel_physical_line(machine),
        last.to_string(),
    ]);
    Ok(scenario)
}

/// The offsets in `kernel` of its loadable segments' program headers. gABI
/// ch. 4, "ELF Header": `e_phoff` is the eight bytes at 32 and `e_phnum` the
/// two at 56; ch. 5, "Program Header": a header is 56 bytes and starts with
/// its type, 1 for a loadable segment.
fn load_headers(kernel: &[u8]) -> Result<Vec<usize>> {
    let table = u64::from_le_bytes(kernel[32..40].try_into().expect("eight bytes"));
    let table = usize::try_from(table).map_err(|_| "the kernel's table offset is too large")?;
    let count = u16::from_le_bytes([kernel[56], kernel[57]]);
    Ok((0..usize::from(count))
        .map(|i| table + 56 * i)
        .filter(|&at| kernel.get(at..at + 4) == Some(&1u32.to_le_bytes()[..]))
        .collect())
}

/// Reads the eight-byte little-endian field at `at`.
fn get_u64(file: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(file[at..at + 8].try_into().expect("eight bytes"))
}

/// Writes the eight-byte little-endian field at `at`.
fn set_u64(file: &mut [u8], at: usize, value: u64) {
    file[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
thread_local! {
    // One call consumes both private paths, even when a read fails.
    static KERNEL_CHECK_PATHS: std::cell::Cell<Option<(PathBuf, PathBuf)>> =
        const { std::cell::Cell::new(None) };
}

/// Runs the ELF reader on the kernel file [`build`] produced, and checks
/// that the full kernel file it left next to the build loads the same pages.
fn check_kernel() -> Result<()> {
    let read = |path: PathBuf| {
        fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))
    };
    let (lean_path, full_path) = (kernel_image(), full_kernel(&root()));
    #[cfg(test)]
    let (lean_path, full_path) = KERNEL_CHECK_PATHS.take().unwrap_or((lean_path, full_path));
    let lean = read(lean_path)?;
    print!("kernel file check passed: {}", describe_kernel(&lean)?);
    // The build that put the lean file on the disk left the full one here.
    let full = read(full_path)?;
    let parse = |bytes| {
        bismuth_elf::Elf::parse(bytes)
            .map_err(|error| format!("the ELF reader rejected the kernel: {error:?}"))
    };
    let images = page_images(&lean, &parse(&lean)?);
    if images != page_images(&full, &parse(&full)?) {
        return Err("the lean kernel file loads other pages than the full one".into());
    }
    let pages: usize = images.iter().map(|image| image.len() / 4096).sum();
    println!(
        "the lean kernel file, {} bytes, and the full one, {} bytes, load the same {pages} pages",
        lean.len(),
        full.len()
    );
    Ok(())
}

#[cfg(test)]
type ReproBuild = Box<dyn Fn(&Path, &[&str]) -> Result<PathBuf>>;

#[cfg(test)]
thread_local! {
    // Take the private roots and their builder together, before any cleanup.
    static REPRO_INPUTS: std::cell::Cell<Option<(PathBuf, PathBuf, ReproBuild)>> =
        const { std::cell::Cell::new(None) };
}

/// Builds the normal kernel in this repository and in a copy of it in a
/// folder of the system's temporary folder, and fails unless the linker's,
/// the full and the lean kernel files are the same bytes in both. Returns a
/// note for the check's summary line.
fn check_reproducible() -> Result<String> {
    let here = root();
    let there = env::temp_dir().join(format!("bismuth-reproducible-{}", std::process::id()));
    #[cfg(test)]
    let (here, there, build_kernel_in) = REPRO_INPUTS
        .take()
        .unwrap_or_else(|| (here, there, Box::new(build_kernel_in)));
    if there.exists() {
        fs::remove_dir_all(&there)
            .map_err(|error| format!("could not clear {}: {error}", there.display()))?;
    }
    let compare = || -> Result<String> {
        copy_tree(&here, &there, &["target", ".git"])?;
        build_kernel_in(&here, &[])?;
        build_kernel_in(&there, &[])?;
        let read = |path: PathBuf| {
            fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))
        };
        let mut sizes = Vec::new();
        for (name, path) in [
            ("linker's", linked_kernel as fn(&Path) -> PathBuf),
            ("full", full_kernel),
            ("lean", lean_kernel),
        ] {
            let (mine, copy) = (read(path(&here))?, read(path(&there))?);
            if mine != copy {
                return Err(format!(
                    "the {name} kernel file differs when built in {}: {} bytes here, {} there",
                    there.display(),
                    mine.len(),
                    copy.len()
                ));
            }
            sizes.push(format!("{name} {} bytes", mine.len()));
        }
        Ok(format!(
            "the same kernel files from another folder ({})",
            sizes.join(", ")
        ))
    };
    let result = compare();
    // A leftover only takes space; the next run clears it.
    let _ = fs::remove_dir_all(&there);
    result
}

/// Copies the folder `from` to `to`, all but the entries of `from` itself
/// named in `skip`.
fn copy_tree(from: &Path, to: &Path, skip: &[&str]) -> Result<()> {
    fs::create_dir_all(to)
        .map_err(|error| format!("could not create {}: {error}", to.display()))?;
    let entries = fs::read_dir(from)
        .map_err(|error| format!("could not list {}: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("could not list {}: {error}", from.display()))?;
        if skip.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        let kind = entry
            .file_type()
            .map_err(|error| format!("could not inspect {}: {error}", entry.path().display()))?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, &[])?;
        } else {
            copy_file(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Builds the boot image as `cargo xtask build` does and measures the
/// footprint report.
///
/// It builds again rather than reusing `target/esp`, because the boot test
/// leaves a `qemu-exit` build there.
fn footprint_report() -> Result<String> {
    build(false)?;
    Ok(footprint::report(&footprint::measure(
        &root(),
        &boot_image(),
        &kernel_image(),
    )?))
}

/// Prints the footprint report, and with `update` stores it as the expected
/// one.
fn snapshot(update: bool) -> Result<()> {
    let report = footprint_report()?;
    print!("{report}");
    if update {
        let path = root().join(footprint::STORED);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
        }
        fs::write(&path, &report)
            .map_err(|error| format!("could not write {}: {error}", footprint::STORED))?;
        println!("stored in {}", footprint::STORED);
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    // A single call takes both inputs before it can return or unwind.
    static SNAPSHOT_INPUTS: std::cell::Cell<Option<(Result<String>, PathBuf)>> =
        const { std::cell::Cell::new(None) };
}

fn snapshot_inputs() -> Result<(String, PathBuf)> {
    #[cfg(test)]
    if let Some((report, path)) = SNAPSHOT_INPUTS.take() {
        return Ok((report?, path));
    }
    Ok((footprint_report()?, root().join(footprint::STORED)))
}

/// Fails, showing the difference, if the footprint report does not match the
/// stored one.
fn check_snapshot() -> Result<()> {
    let (report, path) = snapshot_inputs()?;
    let stored = fs::read_to_string(path).map_err(|error| {
        format!(
            "could not read {}: {error}. Run `cargo xtask snapshot --update` to create it",
            footprint::STORED
        )
    })?;
    match footprint::difference(&stored, &report) {
        None => {
            println!("footprint snapshot matches {}", footprint::STORED);
            Ok(())
        }
        Some(difference) => Err(format!(
            "the footprint differs from {stored_path} (- stored, + now):\n{difference}\
             If the change is intended, run `cargo xtask snapshot --update`, commit \
             {stored_path} and explain each changed line in the pull request",
            stored_path = footprint::STORED
        )),
    }
}

/// Boots the image in QEMU with a window, serial output in this terminal.
fn run() -> Result<()> {
    build(false)?;
    let mut qemu = qemu_command("target/esp", SMALL.memory)?;
    qemu.args(["-serial", "stdio"]);
    run_checked(&mut qemu, "QEMU")
}

/// One boot of the boot stage in QEMU, on a disk of its own.
struct Scenario {
    /// The name printed with the result, also the disk's folder name.
    name: &'static str,
    /// The kernel file to put on the disk, or `None` for no file.
    kernel: Option<Vec<u8>>,
    /// Lines the serial output must contain, in this order.
    lines: Vec<String>,
    /// Lines the serial output must not contain anywhere.
    absent: Vec<String>,
    /// Serial line prefixes that must not appear, including lines with values.
    absent_prefixes: &'static [&'static str],
    /// The exit code QEMU must end with.
    exit_code: i32,
    /// The processor model QEMU imitates (its `-cpu` argument), or `None`
    /// for QEMU's default.
    cpu: Option<&'static str>,
    /// The kernel's fault report the serial output must contain, if any.
    fault: Option<FaultLine>,
    /// The boot image to put on the disk, or `None` for the one in
    /// `target/esp`.
    boot: Option<PathBuf>,
    /// The memory QEMU gives the machine (its `-m` argument).
    memory: &'static str,
    /// The processors QEMU gives the machine (its `-smp` argument), or
    /// `None` for its default of one.
    processors: Option<&'static str>,
    /// Whether QEMU's machine has no display device (`-vga none`).
    no_display: bool,
    /// Whether QEMU's machine has, instead of its standard display device,
    /// only a frame buffer in the machine's memory (`-vga none -device
    /// ramfb`).
    ramfb: bool,
    /// For a kernel built with `wait-at-end`: the start of the line after
    /// which the test captures QEMU's screen, compares it with the kernel's
    /// lines rendered here, and ends QEMU itself.
    capture: Option<&'static str>,
    /// More options for QEMU's q35 machine (a second `-machine` argument,
    /// which QEMU adds to the first), or `None`.
    machine: Option<&'static str>,
    /// More QEMU arguments, for devices the machine gets besides its own.
    devices: Vec<String>,
    /// A disk image to make before the boot, for a device that needs one:
    /// its path from the repository root.
    image: Option<String>,
    /// What the image holds: what this gives, or 1 MiB of zeros if None.
    contents: Option<fn() -> Vec<u8>>,
}

impl Scenario {
    fn new(name: &'static str, kernel: Option<&[u8]>, line: String, exit_code: i32) -> Self {
        Scenario {
            name,
            kernel: kernel.map(<[u8]>::to_vec),
            lines: vec![BOOT_MARKER.to_string(), line],
            absent: Vec::new(),
            absent_prefixes: &[],
            exit_code,
            cpu: None,
            fault: None,
            boot: None,
            memory: SMALL.memory,
            processors: None,
            no_display: false,
            ramfb: false,
            capture: None,
            machine: None,
            devices: Vec::new(),
            image: None,
            contents: None,
        }
    }

    fn error(name: &'static str, kernel: Option<&[u8]>, reason: &str) -> Self {
        let line = format!("BISMUTH KERNEL FILE ERROR: {reason}");
        Scenario::new(name, kernel, line, QEMU_FAILURE_EXIT)
    }

    fn place_error(name: &'static str, kernel: &[u8], reason: &str) -> Self {
        let line = format!("BISMUTH KERNEL PLACE ERROR: {reason}");
        Scenario::new(name, Some(kernel), line, QEMU_FAILURE_EXIT)
    }
}

/// The boot scenarios, built from the real kernel file `kernel`.
///
/// The normal one expects the entry point and loadable segment count that
/// the ELF reader finds in the same file here, as [`check_kernel`] reports,
/// and the sum of the pages [`page_images`] lays out. The last three change
/// program headers so the file still reads but cannot be placed.
fn scenarios(kernel: &[u8]) -> Result<Vec<Scenario>> {
    let elf = bismuth_elf::Elf::parse(kernel)
        .map_err(|error| format!("the ELF reader rejected the kernel: {error:?}"))?;
    let ok = format!(
        "BISMUTH KERNEL FILE OK entry={:#x} segments={} bytes={}",
        elf.entry(),
        elf.segments().count(),
        kernel.len()
    );
    let mut bad_signature = kernel.to_vec();
    bad_signature[1] = b'X';
    // Cut in the middle of the last program header. gABI ch. 4, "ELF
    // Header": `e_phoff` is the eight bytes at 32 and `e_phnum` the two at
    // 56; a program header is 56 bytes.
    let table = u64::from_le_bytes(kernel[32..40].try_into().expect("eight bytes"));
    let count = u16::from_le_bytes([kernel[56], kernel[57]]);
    let table = usize::try_from(table).map_err(|_| "the kernel's table offset is too large")?;
    let cut = table + 56 * usize::from(count.max(1) - 1) + 28;
    let truncated = kernel
        .get(..cut)
        .ok_or("the kernel is too short to truncate")?;
    let normal = with_frames(
        with_acpi(
            started("normal", kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );

    // gABI ch. 4, "ELF Header": `e_entry` is the eight bytes at 24; ch. 5,
    // "Program Header": `p_vaddr` is at 16 and `p_memsz` at 40 in a header.
    let loads = load_headers(kernel)?;
    let &[first, .., last] = loads.as_slice() else {
        return Err("the kernel needs two loadable segments for the boot scenarios".into());
    };
    // Aim for 2 MiB, rounding the distance down to a multiple of every
    // loadable segment's alignment, including those with no memory.
    // The ELF reader checked each alignment above one is a power of two.
    let alignment = elf.segments().fold(place::PAGE_SIZE, |largest, segment| {
        largest.max(segment.align)
    });
    let distance = (place::KERNEL_BASE - 0x20_0000) & !(alignment - 1);
    let low = |address: u64| address.wrapping_sub(distance);
    let mut linked_low = kernel.to_vec();
    set_u64(&mut linked_low, 24, low(get_u64(kernel, 24)));
    for &at in &loads {
        set_u64(&mut linked_low, at + 16, low(get_u64(kernel, at + 16)));
    }
    // Duplicate a whole nonempty PT_LOAD so its address, file extent and
    // alignment still agree. Placement numbers every loadable header,
    // including empty ones, but compares only segments that take pages.
    let mut nonempty = elf
        .segments()
        .enumerate()
        .filter_map(|(index, segment)| (segment.memory_size != 0).then_some(index));
    let source_index = nonempty.next().ok_or("no segment takes a page")?;
    // With only one populated segment, use a different loadable slot.
    let target_index = nonempty
        .next()
        .unwrap_or(if source_index == 0 { 1 } else { 0 });
    let mut shared_page = kernel.to_vec();
    let source = loads[source_index];
    shared_page.copy_within(source..source + 56, loads[target_index]);
    let shared_reason = format!(
        "segments {} and {} share a page",
        source_index.min(target_index),
        source_index.max(target_index)
    );
    // The last segment grown to the whole limit on its own.
    let mut too_large = kernel.to_vec();
    set_u64(
        &mut too_large,
        last + 40,
        place::PAGE_LIMIT * place::PAGE_SIZE,
    );
    let grown = bismuth_elf::Elf::parse(&too_large)
        .map_err(|error| format!("the ELF reader rejected the grown kernel: {error:?}"))?;
    let pages: usize = page_images(&too_large, &grown)
        .iter()
        .map(|image| image.len() / 4096)
        .sum();
    // The last segment grown by two pages it does not fill from the file,
    // so it takes three or more: every page must be cleared, copied,
    // summed and mapped, not only the first.
    let mut long = kernel.to_vec();
    set_u64(
        &mut long,
        last + 40,
        get_u64(kernel, last + 40) + 2 * place::PAGE_SIZE,
    );
    let long_segment = with_frames(
        with_acpi(
            started("long-segment", &long, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    // Give the last segment one byte of zero-filled memory at the start
    // of the last page. With no file bytes, offset zero and page alignment,
    // its ELF header is valid whatever the original segment contained.
    let mut top_page = kernel.to_vec();
    set_u64(&mut top_page, last + 8, 0); // p_offset
    set_u64(&mut top_page, last + 16, !(place::PAGE_SIZE - 1)); // p_vaddr
    set_u64(&mut top_page, last + 32, 0); // p_filesz
    set_u64(&mut top_page, last + 40, 1); // p_memsz
    set_u64(&mut top_page, last + 48, place::PAGE_SIZE); // p_align
    // The real kernel on a processor without no-execute pages: the
    // `qemu64` model, QEMU's default for this machine, with the feature
    // (CPUID 80000001h, EDX bit 20) taken away.
    let mut no_execute = Scenario::new("no-execute", Some(kernel), ok.clone(), QEMU_FAILURE_EXIT);
    no_execute.lines.push(copied_line(kernel, &elf));
    no_execute
        .lines
        .push("BISMUTH KERNEL MAP ERROR: the processor cannot mark pages no-execute".into());
    no_execute.cpu = Some(NO_EXECUTE_CPU);
    no_execute.absent.push(CONSOLE_AFTER_SWITCH.to_string());
    // Entered at the first byte of the first segment, which the kernel
    // linker makes read-only.
    let mut entry_not_code = kernel.to_vec();
    set_u64(&mut entry_not_code, 24, get_u64(kernel, first + 16));

    Ok(vec![
        normal,
        Scenario::error("missing", None, "file not found"),
        Scenario::error("empty", Some(&[]), "file is empty"),
        Scenario::error(
            "bad-signature",
            Some(&bad_signature),
            "ELF reader: BadSignature",
        ),
        Scenario::error(
            "truncated",
            Some(truncated),
            "ELF reader: ProgramHeadersOutsideFile",
        ),
        Scenario::place_error(
            "linked-low",
            &linked_low,
            "entry point below 0xffffffff80000000",
        ),
        Scenario::place_error("shared-page", &shared_page, &shared_reason),
        Scenario::place_error(
            "too-large",
            &too_large,
            &format!(
                "{pages} pages, more than the limit of {}",
                place::PAGE_LIMIT
            ),
        ),
        long_segment,
        Scenario::place_error(
            "entry-not-code",
            &entry_not_code,
            "entry point not in an executable segment",
        ),
        Scenario::place_error(
            "top-page",
            &top_page,
            &format!(
                "segment {} uses the last page of the address range",
                loads.len() - 1
            ),
        ),
        no_execute,
    ])
}

/// The kernel built with its `panic-at-entry` feature, `panicking`: started
/// like the normal kernel, it prints the panic line and QEMU exits with the
/// kernel's failure code.
fn panic_scenario(panicking: &[u8]) -> Result<Scenario> {
    let mut scenario = started("kernel-panic", panicking, KERNEL_PANIC, KERNEL_FAILURE_EXIT)?;
    // It panics before it checks the map of physical memory, so neither
    // the line announcing the check nor the proof's line is printed.
    scenario.lines.remove(scenario.lines.len() - 2);
    scenario.lines.remove(scenario.lines.len() - 2);
    scenario.absent.push(KERNEL_MARKER.to_string());
    Ok(scenario)
}

/// The kernel's report of a processor exception, as a fault scenario
/// expects it: `BISMUTH KERNEL FAULT vector=<n> <name> error=0x<code>
/// rip=0x<address> rsp=0x<address>`, and for a page fault ` cr2=0x<address>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FaultLine {
    /// Everything up to and including the error code, exactly.
    start: String,
    /// Where the reported instruction must be, or `None` where the manual
    /// leaves it undefined (a double fault).
    rip: Option<Range<u64>>,
    /// Where the reported stack pointer must be.
    rsp: Range<u64>,
    /// Where the address in CR2 must be, for a page fault; `None` means the
    /// line must have no `cr2`.
    cr2: Option<Range<u64>>,
    /// RIP and CR2 must both equal the earlier proof frame in the map.
    proof_frame: bool,
}

/// How every fault report starts.
const FAULT_MARKER: &str = "BISMUTH KERNEL FAULT ";

impl FaultLine {
    /// Says why the kernel's fault report `line` is not this one, or `None`
    /// if it is.
    fn mismatch(&self, line: &str, named: &Named) -> Option<String> {
        let target = if self.proof_frame {
            let Some((_, frame)) = named.iter().rev().find(|(name, _)| name == "proof-frame")
            else {
                return Some("fault report needs the earlier proof frame".to_string());
            };
            let Some(address) = frame
                .checked_mul(place::PAGE_SIZE)
                .and_then(|physical| PHYSICAL_MAP.start.checked_add(physical))
            else {
                return Some("proof frame address overflows".to_string());
            };
            Some(address)
        } else {
            None
        };
        let Some(rest) = line.strip_prefix(&self.start) else {
            return Some(format!("{line:?} does not start {:?}", self.start));
        };
        let mut wanted = vec![("rip", self.rip.clone()), ("rsp", Some(self.rsp.clone()))];
        if let Some(cr2) = &self.cr2 {
            wanted.push(("cr2", Some(cr2.clone())));
        }
        let fields: Vec<&str> = rest.split(' ').skip(1).collect();
        if !rest.starts_with(' ') || fields.len() != wanted.len() {
            return Some(format!("{line:?} does not have the fields {wanted:x?}"));
        }
        for ((name, range), field) in wanted.into_iter().zip(fields) {
            let value = field
                .strip_prefix(name)
                .and_then(|field| field.strip_prefix("=0x"))
                .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|digits| u64::from_str_radix(digits, 16).ok());
            match (value, range) {
                (None, _) => return Some(format!("{field:?} is not {name}=0x<hexadecimal>")),
                (Some(value), Some(range)) if !range.contains(&value) => {
                    return Some(format!("{name}={value:#x} is outside {range:#x?}"));
                }
                (Some(value), _)
                    if (name == "rip" || name == "cr2")
                        && target.is_some_and(|target| value != target) =>
                {
                    return Some(format!(
                        "{name}={value:#x} is not the proof frame address {target:#x?}"
                    ));
                }
                _ => {}
            }
        }
        None
    }
}

/// One deliberate fault the kernel can be built to make: the kernel feature
/// that makes it, the scenario's name, and what the report must say.
struct DeliberateFault {
    feature: &'static str,
    vector: u8,
    name: &'static str,
    error: u64,
    /// Where the instruction is: in the code, in the writable data, or
    /// undefined.
    rip: Place,
    /// Where the stack pointer is.
    rsp: Range<u64>,
    /// Where the touched address is, for a page fault.
    cr2: Option<Place>,
    /// The machine it is made on.
    machine: &'static Machine,
}

/// A part of the kernel's address range a report is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The segment that may be run.
    Code,
    /// The segment that may only be read.
    ReadOnly,
    /// The segment that may be written.
    Writable,
    /// The unmapped page below the stack.
    Guard,
    /// The map of physical memory: its top-level entry's 512 GiB.
    Map,
    /// The first missing block of the host's 5 GiB fixture, at physical 2 GiB.
    Hole,
    /// The pages the page the kernel's proof writes to may be on the
    /// fault's machine, read as lower-half addresses.
    Lower,
    /// The first page of the device area, where the kernel maps the local
    /// interrupt controller.
    Device,
    /// Anywhere: the manual leaves it undefined.
    Undefined,
}

/// The kernel's stack, which the boot stage maps.
const KERNEL_STACK: Range<u64> = place::STACK_BOTTOM..place::STACK_TOP;
/// The kernel's stack and its guard page below, where the stack pointer is
/// when the stack has overflowed.
const OVERFLOWED_STACK: Range<u64> = place::STACK_GUARD..place::STACK_BOTTOM + place::PAGE_SIZE;

/// The faults the kernel's `fault-*` features make, in the order their
/// scenarios run. Page-fault error codes are SDM vol. 3A, "Interrupt
/// 14—Page-Fault Exception (#PF)": bit 0 the page was present, bit 1 a
/// write, bit 4 an instruction fetch.
const DELIBERATE_FAULTS: [DeliberateFault; 12] = [
    DeliberateFault {
        feature: "fault-divide",
        vector: 0,
        name: "#DE",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: None,
        machine: &SMALL,
    },
    DeliberateFault {
        feature: "fault-invalid-opcode",
        vector: 6,
        name: "#UD",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: None,
        machine: &SMALL,
    },
    // A present page, written.
    DeliberateFault {
        feature: "fault-write-read-only",
        vector: 14,
        name: "#PF",
        error: 0x3,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: Some(Place::ReadOnly),
        machine: &SMALL,
    },
    // A present page, fetched from: the instruction is the address itself.
    DeliberateFault {
        feature: "fault-run-data",
        vector: 14,
        name: "#PF",
        error: 0x11,
        rip: Place::Writable,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Writable),
        machine: &SMALL,
    },
    // A missing page, read.
    DeliberateFault {
        feature: "fault-guard-page",
        vector: 14,
        name: "#PF",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Guard),
        machine: &SMALL,
    },
    // The page fault cannot be delivered on the overflowed stack, so the
    // processor raises a double fault, on its own stack, with error code 0
    // and the saved instruction undefined.
    DeliberateFault {
        feature: "fault-stack-overflow",
        vector: 8,
        name: "#DF",
        error: 0,
        rip: Place::Undefined,
        rsp: OVERFLOWED_STACK,
        cr2: None,
        machine: &SMALL,
    },
    // `int 254`: the last gate nobody owns, reached by software, to the
    // default handler. 255 is the spurious interrupt's, which returns: every
    // boot raises it once (`returned=1` on the `LAPIC` line), which shows
    // the table reaches it.
    DeliberateFault {
        feature: "fault-unowned-vector",
        vector: 254,
        name: "interrupt",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: None,
        machine: &SMALL,
    },
    // A call into the map of physical memory, at a free page that holds
    // `ret`: a present page, fetched from, so the map is not executable.
    DeliberateFault {
        feature: "fault-run-map",
        vector: 14,
        name: "#PF",
        error: 0x11,
        rip: Place::Map,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Map),
        machine: &SMALL,
    },
    // A read of a 2 MiB block inside the map's reach that holds no memory,
    // so is left out: a missing page, read. With 256 MiB there is none; with
    // 5 GiB the 2 GiB below 4 GiB hold none.
    DeliberateFault {
        feature: "fault-read-hole",
        vector: 14,
        name: "#PF",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Hole),
        machine: &LARGE,
    },
    // A read of the free page's physical address as a lower-half address,
    // which the firmware mapped to itself: after the switch the kernel's
    // table maps nothing there, so a missing page, read.
    DeliberateFault {
        feature: "fault-read-lower",
        vector: 14,
        name: "#PF",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Lower),
        machine: &SMALL,
    },
    // A call into the local interrupt controller's mapping: a present page,
    // fetched from, so device mappings are not executable.
    DeliberateFault {
        feature: "fault-run-device",
        vector: 14,
        name: "#PF",
        error: 0x11,
        rip: Place::Device,
        rsp: KERNEL_STACK,
        cr2: Some(Place::Device),
        machine: &SMALL,
    },
    // `ud2` with interrupts on and the periodic timer running, once a tick
    // has arrived: the report is the same as with interrupts off.
    DeliberateFault {
        feature: "fault-interrupts-on",
        vector: 6,
        name: "#UD",
        error: 0,
        rip: Place::Code,
        rsp: KERNEL_STACK,
        cr2: None,
        machine: &SMALL,
    },
];

/// The first page of the device area (`kernel/src/space.rs`).
const DEVICE_PAGE: Range<u64> = 0xFFFF_8080_0000_0000..0xFFFF_8080_0000_1000;

/// The map of physical memory's addresses: top-level entry 256's 512 GiB
/// from the start of the kernel's half (`boot/src/physical.rs`).
const PHYSICAL_MAP: Range<u64> = 0xFFFF_8000_0000_0000..0xFFFF_8080_0000_0000;

/// The scenario for the kernel file `kernel`, built with `fault`'s feature:
/// started like the normal kernel, it goes as far as its leak test, on its
/// own address table, then makes the fault and reports it with its own
/// line, and QEMU exits with the kernel's failure code. The firmware's handler must not run, nor the kernel's
/// normal end.
fn fault_scenario(fault: &DeliberateFault, kernel: &[u8]) -> Result<Scenario> {
    let elf = bismuth_elf::Elf::parse(kernel).map_err(|error| {
        format!(
            "the ELF reader rejected the {} kernel: {error:?}",
            fault.feature
        )
    })?;
    let range = |place: Place| -> Result<Range<u64>> {
        let wanted = |flags: bismuth_elf::Flags| match place {
            Place::Code => flags.execute,
            Place::ReadOnly => !flags.write && !flags.execute,
            Place::Writable => flags.write,
            Place::Guard
            | Place::Map
            | Place::Hole
            | Place::Lower
            | Place::Device
            | Place::Undefined => false,
        };
        match place {
            Place::Guard => return Ok(place::STACK_GUARD..place::STACK_BOTTOM),
            Place::Map => return Ok(PHYSICAL_MAP),
            // Host fixture expectation, independent of the kernel's hole search.
            Place::Hole => {
                return Ok(PHYSICAL_MAP.start + (2 << 30)..PHYSICAL_MAP.start + (2 << 30) + 1);
            }
            Place::Lower => {
                let (least, most) = fault.machine.frame;
                return Ok(least * place::PAGE_SIZE..(most + 1) * place::PAGE_SIZE);
            }
            Place::Device => return Ok(DEVICE_PAGE),
            Place::Undefined => return Ok(0..u64::MAX),
            _ => {}
        }
        let mut segments = elf
            .segments()
            .filter(|segment| segment.memory_size > 0 && wanted(segment.flags));
        match (segments.next(), segments.next()) {
            (Some(segment), None) => Ok(segment.address..segment.address + segment.memory_size),
            _ => Err(format!(
                "the {} kernel needs exactly one {place:?} segment",
                fault.feature
            )),
        }
    };
    // The lines of a normal boot up to the screen's, after the timer's and
    // the walk of the PCI buses, on the kernel's own table; `started` adds
    // one more.
    let mut scenario = with_frames(
        with_acpi(
            started_on(
                fault.feature,
                kernel,
                "",
                KERNEL_FAILURE_EXIT,
                fault.machine,
            )?,
            1,
        ),
        fault.machine,
    );
    scenario.lines.pop();
    scenario.fault = Some(FaultLine {
        start: format!(
            "BISMUTH KERNEL FAULT vector={} {} error={:#x}",
            fault.vector, fault.name, fault.error
        ),
        rip: (fault.rip != Place::Undefined)
            .then(|| range(fault.rip))
            .transpose()?,
        rsp: fault.rsp.clone(),
        cr2: fault.cr2.map(range).transpose()?,
        proof_frame: fault.rip == Place::Map,
    });
    scenario.absent.push(KERNEL_MARKER.to_string());
    Ok(scenario)
}

/// The real kernel file `kernel`, started by the boot image `boot`, built
/// with the boot stage's `damage-handoff` feature, which damages the hand-off
/// structure's marker after writing it: the kernel refuses the structure
/// and stops with its failure code.
fn damaged_handoff_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let mut scenario = started(
        "damaged-handoff",
        kernel,
        "BISMUTH KERNEL HANDOFF ERROR: the marker is wrong",
        KERNEL_FAILURE_EXIT,
    )?;
    // The kernel's `MEMORY` line, the line announcing the map's check and
    // the proof's line are not printed.
    scenario.lines.remove(scenario.lines.len() - 2);
    scenario.lines.remove(scenario.lines.len() - 2);
    scenario.lines.remove(scenario.lines.len() - 2);
    scenario.absent.push(KERNEL_MARKER.to_string());
    scenario.boot = Some(boot);
    Ok(scenario)
}

/// The real kernel file `kernel`, started by the boot image `boot`, built
/// with the boot stage's `damage-physical-map` feature, which moves the
/// physical map's base in the hand-off structure off 2 MiB after writing
/// it: the kernel refuses the structure with its own line and stops with
/// its failure code.
fn damaged_map_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let mut scenario = damaged_handoff_scenario(kernel, boot)?;
    scenario.name = "damaged-physical-map";
    if let Some(last) = scenario.lines.last_mut() {
        *last = "BISMUTH KERNEL HANDOFF ERROR: the physical map's fields are bad".to_string();
    }
    Ok(scenario)
}

/// A readable version 1.0 hand-off has regions but no physical map.
fn legacy_handoff_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let mut scenario = damaged_handoff_scenario(kernel, boot)?;
    scenario.name = "legacy-handoff";
    if let Some(last) = scenario.lines.last_mut() {
        *last = "BISMUTH KERNEL HANDOFF ERROR: version 1.0 has no physical map".to_string();
    }
    scenario.absent_prefixes = &[
        "BISMUTH KERNEL MEMORY ",
        "BISMUTH KERNEL CHECKING PHYSICAL MAP ",
        "BISMUTH KERNEL PHYSICAL MAP ",
        "BISMUTH KERNEL ACPI ",
        "BISMUTH KERNEL FRAMES ",
        FAULT_MARKER,
    ];
    Ok(scenario)
}

/// The real kernel file `kernel`, started by the boot image `boot`, built
/// with the boot stage's `move-physical-map` feature, which moves the
/// physical map's base in the hand-off structure by 512 GiB, under
/// top-level entry 257, where nothing is mapped: the base still keeps the
/// reader's rules, so the kernel prints the line announcing the map's
/// check with the moved base, and its first read through the map raises a
/// page fault (not present, a read) at an address under entry 257, which
/// it reports with its own line.
fn moved_map_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let mut scenario = started("moved-physical-map", kernel, "", KERNEL_FAILURE_EXIT)?;
    // No proof line and no last line: the announcement, with the base
    // moved, is the last line before the fault.
    scenario.lines.pop();
    scenario.lines.pop();
    if let Some(last) = scenario.lines.last_mut() {
        *last = CHECKING_MAP.replace("0xffff800000000000", "0xffff808000000000");
    }
    scenario.fault = Some(FaultLine {
        start: "BISMUTH KERNEL FAULT vector=14 #PF error=0x0".to_string(),
        rip: Some(kernel_code(kernel)?),
        rsp: KERNEL_STACK,
        cr2: Some(PHYSICAL_MAP.end..PHYSICAL_MAP.end + (PHYSICAL_MAP.end - PHYSICAL_MAP.start)),
        proof_frame: false,
    });
    scenario.absent.push(KERNEL_MARKER.to_string());
    scenario.boot = Some(boot);
    Ok(scenario)
}

/// The real kernel file `kernel` on `machine`, started by the boot image
/// `boot`, built with one of the boot stage's ACPI test features: started
/// like the normal kernel up to its physical map line, then the kernel's
/// ACPI error line ending `reason`, and QEMU exits with the kernel's
/// failure code.
fn acpi_error_scenario(
    name: &'static str,
    kernel: &[u8],
    boot: PathBuf,
    reason: &str,
    machine: &Machine,
) -> Result<Scenario> {
    let last = format!("BISMUTH KERNEL ACPI ERROR: {reason}");
    let mut scenario = started_on(name, kernel, &last, KERNEL_FAILURE_EXIT, machine)?;
    scenario.absent.push(KERNEL_MARKER.to_string());
    scenario.boot = Some(boot);
    Ok(scenario)
}

/// The scenarios of the boot stage's ACPI test features, each with the
/// boot image built with it: no root pointer; one at 2 GiB, past the
/// map's reach with 256 MiB and in the 2 GiB below 4 GiB that hold no
/// memory with 5 GiB; one at 640 KiB, which the memory map does not list
/// though its 2 MiB block holds memory; one at 4 KiB in mapped usable
/// RAM outside ACPI memory; and the firmware's MADT with one
/// byte flipped, whose address the test cannot know.
fn acpi_error_scenarios(
    kernel: &[u8],
    none: PathBuf,
    moved: PathBuf,
    unlisted: PathBuf,
    ram: PathBuf,
    damaged: PathBuf,
) -> Result<Vec<Scenario>> {
    Ok(vec![
        acpi_error_scenario(
            "no-acpi-root",
            kernel,
            none,
            "the hand-off gives no root pointer",
            &SMALL,
        )?,
        acpi_error_scenario(
            "acpi-root-past-reach",
            kernel,
            moved.clone(),
            "the root pointer at 0x80000000 reaches past the map of physical memory",
            &SMALL,
        )?,
        acpi_error_scenario(
            "acpi-root-in-hole",
            kernel,
            moved,
            "the root pointer at 0x80000000 is in a 2 MiB block the map leaves out",
            &LARGE,
        )?,
        acpi_error_scenario(
            "acpi-root-unlisted",
            kernel,
            unlisted,
            "the root pointer at 0xa0000 is in memory the map does not cover",
            &SMALL,
        )?,
        acpi_error_scenario(
            "acpi-root-in-usable-ram",
            kernel,
            ram,
            "the root pointer at 0x1000 is not in ACPI memory",
            &SMALL,
        )?,
        acpi_error_scenario(
            "damaged-madt",
            kernel,
            damaged,
            "the MADT at [hex] fails its checksum",
            &SMALL,
        )?,
    ])
}

/// The real kernel file `kernel` started by the boot image `boot`, built
/// with `move-listed-table`, whose table of tables names 640 KiB, which the
/// memory map does not list, for its first table: the kernel skips that
/// table with a line of its own, counts it on its ACPI line and ends
/// normally.
fn listed_table_skipped_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    one_skip_scenario(
        "listed-table-skipped",
        kernel,
        boot,
        "BISMUTH KERNEL ACPI SKIPPED entry 0: the table at 0xa0000 is in memory the map does \
         not cover",
    )
}

/// The real kernel file `kernel` started by the boot image `boot`, whose
/// tables make the kernel skip one listed table with the line `skip`: a
/// normal boot that counts the table as skipped on its ACPI line.
fn one_skip_scenario(
    name: &'static str,
    kernel: &[u8],
    boot: PathBuf,
    skip: &str,
) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started(name, kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    let at = line_starting(&scenario, "BISMUTH KERNEL ACPI ")?;
    scenario.lines[at] = scenario.lines[at].replace(
        "read=[=acpi_tables] skipped=0",
        "read=[=acpi_tables-1] skipped=1",
    );
    scenario.lines.insert(at, skip.to_string());
    scenario.boot = Some(boot);
    Ok(scenario)
}

/// The real kernel file `kernel` started by the boot image `boot`, built
/// with `damage-mcfg`, whose MCFG fails its checksum: the kernel skips it
/// (QEMU's XSDT lists it fourth, entry 3), finds no other, says it does
/// without the buses and why, walks none, finds no NVMe controller and
/// ends normally, its screen mapped where the buses' MiB would have been.
fn mcfg_refused_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let mut scenario = one_skip_scenario(
        "mcfg-refused",
        kernel,
        boot,
        "BISMUTH KERNEL ACPI SKIPPED entry 3: the MCFG at [hex] fails its checksum",
    )?;
    let walk = line_starting(&scenario, "BISMUTH KERNEL PCI ECAM ")?;
    let end = line_starting(&scenario, "BISMUTH KERNEL PCI WALK ")? + 1;
    scenario.lines.splice(
        walk..end,
        [
            "BISMUTH KERNEL PCI NO MCFG: the MCFG at [hex] fails its checksum".to_string(),
            format!(
                "BISMUTH KERNEL PCI WALK entries=0 buses=0 functions=0 skipped=0 hosts=0 \
                 frames=0 in-use=[=inuse+{TABLE_FRAMES_TAKEN}] stack=[1..={WALK_STACK_LIMIT}]"
            ),
        ],
    );
    let screen = line_starting(&scenario, "BISMUTH KERNEL SCREEN ")?;
    scenario.lines[screen] = screen_line(device_area_before_screen(true, 0), TABLE_FRAMES_TAKEN);
    Ok(scenario)
}

/// The real kernel file `kernel` started by the boot image `boot`, built
/// with `damage-madt-copy`, whose table of tables lists a damaged copy of
/// the MADT first (over QEMU's FACP) and the good MADT after it: the kernel
/// skips the copy and reads the good one, and the boot is otherwise a
/// normal one.
fn madt_copy_refused_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    one_skip_scenario(
        "madt-copy-refused",
        kernel,
        boot,
        "BISMUTH KERNEL ACPI SKIPPED entry 0: the MADT at [hex] fails its checksum",
    )
}

/// The real kernel file `kernel` started by the boot image `boot`, built
/// with `unreadable-tables`, whose table of tables names 640 KiB nine
/// times and then QEMU's tables but its FACP: the kernel prints a skip line
/// for each of the first eight, entries 0 to 7, none for the ninth, then
/// one line with the count of the rest, and ends normally.
fn skip_lines_limited_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    let skip = |entry: u64| {
        format!(
            "BISMUTH KERNEL ACPI SKIPPED entry {entry}: the table at 0xa0000 is in memory the map \
             does not cover"
        )
    };
    let mut scenario = one_skip_scenario("skip-lines-limited", kernel, boot, &skip(0))?;
    let at = line_starting(&scenario, "BISMUTH KERNEL ACPI SKIPPED ")?;
    scenario
        .lines
        .splice(at + 1..at + 1, (1..SKIP_LINES).map(skip));
    scenario.lines.insert(
        at + SKIP_LINES as usize,
        format!(
            "BISMUTH KERNEL ACPI SKIPPED {} more",
            UNREADABLE_TABLES - SKIP_LINES
        ),
    );
    let acpi = at + SKIP_LINES as usize + 1;
    scenario.lines[acpi] = scenario.lines[acpi].replace(
        "read=[=acpi_tables-1] skipped=1",
        &format!("read=[=acpi_tables-{UNREADABLE_TABLES}] skipped={UNREADABLE_TABLES}"),
    );
    scenario.absent.push(skip(SKIP_LINES));
    Ok(scenario)
}

/// How many skipped tables the kernel gives a line of their own
/// (`acpi::SKIPS_SHOWN`, which a unit test holds this to), and how many
/// the `unreadable-tables` boot image makes it skip (`boot/src/main.rs`,
/// `unreadable_tables`).
const SKIP_LINES: u64 = 8;
const UNREADABLE_TABLES: u64 = 9;

/// The real kernel file `kernel` on a machine with two processors and room
/// for four (`-smp 2,maxcpus=4`): QEMU's MADT lists the two missing ones
/// too, not enabled, so the kernel must count two.
fn processors_scenario(kernel: &[u8]) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started("processors", kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            2,
        ),
        &SMALL,
    );
    scenario.processors = Some("2,maxcpus=4");
    Ok(scenario)
}

/// The real kernel file `kernel` on a machine with no display device
/// (`-vga none`): QEMU's firmware then has no Graphics Output Protocol, so
/// the boot stage says so and records none, and the kernel says it has no
/// display and ends normally, printing on the serial port only.
fn no_display_scenario(kernel: &[u8]) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started("no-display", kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    with_walk(&mut scenario, &WITHOUT_DISPLAY_ADAPTER, 1, 0, true)?;
    let display = display_line();
    let screen = default_screen_line();
    for line in &mut scenario.lines {
        if *line == display {
            // `EFI_NOT_FOUND`, UEFI 2.10 appendix D.
            *line = "BISMUTH DISPLAY none: no graphics output protocol, status 0x800000000000000e"
                .to_string();
        } else if *line == screen {
            *line = NO_SCREEN.to_string();
        }
    }
    scenario.no_display = true;
    Ok(scenario)
}

/// The real kernel file `kernel` on a machine whose only display is QEMU's
/// `ramfb` device (`-vga none -device ramfb`), whose frame buffer the
/// firmware allocates in the machine's memory: 800 by 600, blue-green-red,
/// at an address that depends on the firmware's other allocations, in a
/// buffer of 3 MiB, enough for the largest mode OVMF's driver offers (1024
/// by 768). That memory is not of a kind the map covers, but it shares a
/// 2 MiB block with memory that is, so the kernel refuses to map it, says
/// so on its screen line, and ends normally on the serial port only.
fn ramfb_scenario(kernel: &[u8]) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started("ramfb", kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    with_walk(&mut scenario, &WITHOUT_DISPLAY_ADAPTER, 1, 0, true)?;
    let display = display_line();
    let screen = default_screen_line();
    for line in &mut scenario.lines {
        if *line == display {
            *line = "BISMUTH DISPLAY mode=[0..=1000] of [1..=1000] width=800 height=600 format=1 \
                     per-line=800 masks=0x0,0x0,0x0,0x0 base=[hex] size=3145728"
                .to_string();
        } else if *line == screen {
            *line = "BISMUTH KERNEL SCREEN ERROR: the range shares a 2 MiB block the map maps at \
                     [hex]"
                .to_string();
        }
    }
    scenario.ramfb = true;
    Ok(scenario)
}

/// The kernel file built with `wait-at-end`, `waiting`, which halts after
/// its last line instead of ending QEMU: a normal boot, after whose last
/// line the test captures the screen, compares it with the kernel's lines
/// rendered here, and ends QEMU, which then exits with 0.
fn screen_scenario(waiting: &[u8]) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(started("screen", waiting, KERNEL_MARKER, 0)?, 1),
        &SMALL,
    );
    scenario.capture = Some(KERNEL_MARKER);
    Ok(scenario)
}

/// The kernel file built with `screen-scroll`, and so `wait-at-end`,
/// `scrolling`: the `screen` scenario with the kernel's scroll lines
/// (`kernel_screen::scroll_line`) before its last line, enough for its
/// screen to scroll many times before the test captures and compares it.
fn screen_scroll_scenario(scrolling: &[u8]) -> Result<Scenario> {
    let mut scenario = screen_scenario(scrolling)?;
    scenario.name = "screen-scroll";
    let at = line_starting(&scenario, KERNEL_MARKER)?;
    let lines = (1..=kernel_screen::SCROLL_LINES).map(|number| {
        let mut line = String::new();
        kernel_screen::scroll_line(number, &mut |text| line.push_str(text));
        line.trim_end_matches('\n').to_string()
    });
    scenario.lines.splice(at..at, lines);
    Ok(scenario)
}

/// The deliberate fault `fault` with its kernel file built with
/// `wait-at-end` too, `waiting`: its fault scenario, after whose `FAULT`
/// line the test captures the screen, which must show that line as well
/// as the serial port, and ends QEMU.
fn screen_fault_scenario(fault: &DeliberateFault, waiting: &[u8]) -> Result<Scenario> {
    let mut scenario = fault_scenario(fault, waiting)?;
    scenario.name = "screen-fault";
    scenario.exit_code = 0;
    scenario.capture = Some(FAULT_MARKER);
    Ok(scenario)
}

/// The q35 machine's option that leaves its HPET out, with its ACPI table.
const NO_HPET: &str = "hpet=off";
/// And the one that leaves out the interval timer too.
const NO_CLOCK: &str = "hpet=off,pit=off";

/// The real kernel file `kernel` on a machine without an HPET
/// (`-machine hpet=off`): the kernel measures its timer against the
/// interval timer's channel 2 instead, and ends normally.
fn no_hpet_scenario(kernel: &[u8]) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started("no-hpet", kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    let at = line_starting(&scenario, "BISMUTH KERNEL CLOCK ")?;
    scenario
        .lines
        .splice(at..at + 2, timer_lines(Reference::Pit)[3..].iter().cloned());
    // No HPET page in the device area, so the screen comes a page sooner.
    with_walk(&mut scenario, &DEFAULT_FUNCTIONS, 1, 0, false)?;
    scenario.machine = Some(NO_HPET);
    Ok(scenario)
}

/// The real kernel file `kernel` started by the boot image `boot`, built
/// with `damage-hpet`, whose HPET table fails its checksum: the kernel
/// skips it (QEMU's XSDT lists it third, entry 2), finds no other, says it
/// falls back to the interval timer and why, measures its timer against
/// that as on a machine without an HPET, and ends normally, its screen a
/// page sooner, since the HPET is not mapped.
fn hpet_refused_scenario(kernel: &[u8], boot: PathBuf) -> Result<Scenario> {
    const REASON: &str = "the HPET table at [hex] fails its checksum";
    let mut scenario = one_skip_scenario(
        "hpet-refused",
        kernel,
        boot,
        &format!("BISMUTH KERNEL ACPI SKIPPED entry 2: {REASON}"),
    )?;
    let at = line_starting(&scenario, "BISMUTH KERNEL CLOCK ")?;
    let mut lines = vec![format!(
        "BISMUTH KERNEL CLOCK FALLBACK to the interval timer: {REASON}"
    )];
    lines.extend(timer_lines(Reference::Pit)[3..].iter().cloned());
    scenario.lines.splice(at..at + 2, lines);
    with_walk(&mut scenario, &DEFAULT_FUNCTIONS, 1, 0, false)?;
    Ok(scenario)
}

/// Where the first of `scenario`'s expected lines that starts with `start`
/// is.
fn line_starting(scenario: &Scenario, start: &str) -> Result<usize> {
    scenario
        .lines
        .iter()
        .position(|line| line.starts_with(start))
        .ok_or_else(|| format!("{} expects no line starting {start:?}", scenario.name))
}

/// The functions of QEMU's q35 machine without its display adapter
/// (`-vga none`, with or without `-device ramfb`, which is not a PCI
/// device): the host bridge and the LPC bridge with its SATA and SMBus
/// functions.
const WITHOUT_DISPLAY_ADAPTER: [&str; 4] = [
    DEFAULT_FUNCTIONS[0],
    DEFAULT_FUNCTIONS[2],
    DEFAULT_FUNCTIONS[3],
    DEFAULT_FUNCTIONS[4],
];

/// `scenario` with its walk of the PCI buses finding `functions` on
/// `buses` buses, their mappings taking `frames` table frames, and its
/// screen line following from that: the frame buffer mapped after the
/// interrupt controllers' pages (the HPET's among them if `hpet`) and
/// those buses, in use the frames the walk's line has plus the
/// mapping's own. The walk and the screen come in that order, so what one
/// maps moves the other.
fn with_walk(
    scenario: &mut Scenario,
    functions: &[&str],
    buses: u64,
    frames: u64,
    hpet: bool,
) -> Result<()> {
    let walk = line_starting(scenario, "BISMUTH KERNEL PCI ECAM ")?;
    let end = line_starting(scenario, "BISMUTH KERNEL PCI WALK ")? + 1;
    scenario
        .lines
        .splice(walk..end, pci_lines(functions, buses, frames));
    let screen = line_starting(scenario, "BISMUTH KERNEL SCREEN ")?;
    scenario.lines[screen] = screen_line(
        device_area_before_screen(hpet, buses),
        TABLE_FRAMES_TAKEN + frames,
    );
    Ok(())
}

/// The kernel file `kernel` on `machine`, with `last` in place of its timer
/// line and everything after it, and QEMU exiting with the kernel's failure
/// code: one whose timer cannot be measured or does not tick, so that it
/// stops before its walk of the PCI buses.
fn timer_error_scenario(name: &'static str, kernel: &[u8], last: &str) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(started(name, kernel, last, KERNEL_FAILURE_EXIT)?, 1),
        &SMALL,
    );
    // Not the timer's line, not the walk's lines, and not the last one,
    // which goes back on.
    let timer = line_starting(&scenario, "BISMUTH KERNEL TIMER ")?;
    scenario.lines.truncate(timer);
    scenario.lines.push(last.to_string());
    scenario.absent.push(KERNEL_MARKER.to_string());
    Ok(scenario)
}

/// The real kernel file `kernel` on a machine with neither an HPET nor an
/// interval timer (`-machine hpet=off,pit=off`): the kernel finds channel
/// 2's count never moves and says so, after its I/O controller's line.
fn no_clock_scenario(kernel: &[u8]) -> Result<Scenario> {
    let mut scenario = timer_error_scenario(
        "no-clock",
        kernel,
        "BISMUTH KERNEL TIMER ERROR: the reference clock did not move in 100000 reads",
    )?;
    // No clock line either.
    let clock = line_starting(&scenario, "BISMUTH KERNEL CLOCK ")?;
    scenario.lines.remove(clock);
    scenario.machine = Some(NO_CLOCK);
    Ok(scenario)
}

/// The kernel file built with its `timer-masked` feature, `masked`, which
/// leaves the timer's entry masked for the ticks: its wait for the first
/// tick ends after 2 s by the HPET, with its own line.
fn timer_masked_scenario(masked: &[u8]) -> Result<Scenario> {
    timer_error_scenario(
        "timer-masked",
        masked,
        "BISMUTH KERNEL TIMER ERROR: no tick within 2000000 us",
    )
}

/// The real kernel file `kernel` on QEMU's default machine with `devices`
/// added: a normal boot whose walk of the PCI buses finds `functions` on
/// `buses` buses, the buses' mappings taking `frames` table frames.
fn pci_scenario(
    name: &'static str,
    kernel: &[u8],
    devices: &[&str],
    functions: &[&str],
    buses: u64,
    frames: u64,
) -> Result<Scenario> {
    let mut scenario = with_frames(
        with_acpi(
            started(name, kernel, KERNEL_MARKER, KERNEL_SUCCESS_EXIT)?,
            1,
        ),
        &SMALL,
    );
    with_walk(&mut scenario, functions, buses, frames, true)?;
    scenario.devices = devices.iter().map(|d| d.to_string()).collect();
    Ok(scenario)
}

/// The root-bus disk and USB controller, also used for the CMB refusal.
fn pci_devices(kernel: &[u8]) -> Result<Scenario> {
    let image = format!("{SCENARIO_DISKS}/pci-devices.img");
    let nvme_drive = format!("if=none,id=nv0,format=raw,file={image}");
    let mut devices = pci_scenario(
        "pci-devices",
        kernel,
        &[
            "-device",
            "qemu-xhci,addr=0x4",
            "-drive",
            &nvme_drive,
            "-device",
            "nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,addr=0x5",
        ],
        &[
            DEFAULT_FUNCTIONS[0],
            DEFAULT_FUNCTIONS[1],
            "0000:00:04.0 vendor=0x1b36 device=0x000d class=0x0c0330 header=0x00 \
             bar0=m64:[hex]",
            "0000:00:05.0 vendor=0x1b36 device=0x0010 class=0x010802 header=0x00 \
             bar0=m64:[hex]",
            DEFAULT_FUNCTIONS[2],
            DEFAULT_FUNCTIONS[3],
            DEFAULT_FUNCTIONS[4],
        ],
        1,
        0,
    )?;
    with_nvme(&mut devices, true, 1, 0)?;
    devices.image = Some(image);
    devices.contents = Some(gpt_image::image);
    Ok(devices)
}

/// Identify the controller normally, then refuse the namespace before
/// creating an I/O queue. The 512-byte GPT image must never be parsed.
fn nvme_1k(kernel: &[u8]) -> Result<Scenario> {
    let mut run = pci_devices(kernel)?;
    run.name = "nvme-1k";
    let image = format!("{SCENARIO_DISKS}/nvme-1k.img");
    for arg in &mut run.devices {
        if arg.starts_with("if=none,id=nv0,") {
            *arg = format!("if=none,id=nv0,format=raw,readonly=on,file={image}");
        } else if arg.starts_with("nvme,") {
            *arg = arg.replace(
                "logical_block_size=512",
                "logical_block_size=1024,physical_block_size=1024",
            );
        }
    }
    run.image = Some(image);
    let namespace = line_starting(&run, "BISMUTH KERNEL NVME NAMESPACE ")?;
    let screen = line_starting(&run, "BISMUTH KERNEL SCREEN ")?;
    run.lines[screen] = screen_line(
        device_area_before_screen(true, 1) + QEMU_NVME_BYTES,
        TABLE_FRAMES_TAKEN + NVME_ADMIN_FRAMES,
    );
    run.lines.splice(namespace..screen, [
        "BISMUTH KERNEL NVME NAMESPACE ERROR: 0000:00:05.0 its blocks are 1024 bytes, not 512 or 4096, which the kernel reads".into(),
        "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=3; left enabled with its admin queues, no I/O queue".into(),
    ]);
    run.absent_prefixes = &[
        "BISMUTH KERNEL NVME NAMESPACE 0000:",
        "BISMUTH KERNEL NVME IO",
        "BISMUTH KERNEL GPT",
    ];
    Ok(run)
}

/// Advertise a controller memory buffer and attach the GPT disk read-only.
/// After reset the driver refuses to start its own queues.
fn nvme_cmb(kernel: &[u8]) -> Result<Scenario> {
    let mut run = pci_devices(kernel)?;
    run.name = "nvme-cmb";
    let image = format!("{SCENARIO_DISKS}/nvme-cmb.img");
    for arg in &mut run.devices {
        if arg.starts_with("if=none,id=nv0,") {
            *arg = format!("if=none,id=nv0,format=raw,readonly=on,file={image}");
        } else if arg.starts_with("nvme,") {
            arg.push_str(",cmb_size_mb=1");
        }
    }
    run.image = Some(image);
    let pci = line_starting(&run, "BISMUTH KERNEL PCI 0000:00:05.0 ")?;
    run.lines[pci].push_str(" bar2=m64p:[hex]");
    let enable = line_starting(&run, "BISMUTH KERNEL NVME ENABLE ")?;
    let screen = line_starting(&run, "BISMUTH KERNEL SCREEN ")?;
    // Three frames were lent before the refusal. No I/O frames were taken.
    run.lines[screen] = screen_line(
        device_area_before_screen(true, 1) + QEMU_NVME_BYTES,
        TABLE_FRAMES_TAKEN + NVME_ADMIN_FRAMES,
    );
    run.lines.splice(
        enable..screen,
        [
            "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 it has a controller memory buffer \
             a reset may leave enabled, so it is not brought up; left disabled, bus mastering off, \
             as the reset left it"
                .into(),
        ],
    );
    run.absent_prefixes = &[
        "BISMUTH KERNEL NVME ENABLE 0000:",
        "BISMUTH KERNEL NVME IDENTIFY",
        "BISMUTH KERNEL NVME NAMESPACE",
        "BISMUTH KERNEL NVME IO",
        "BISMUTH KERNEL GPT",
        "BISMUTH KERNEL NVME LEFT",
    ];
    Ok(run)
}

/// The scenarios that add devices to the machine, checked against what
/// QEMU's monitor lists for it (`info pci`): an NVMe controller (class 01,
/// subclass 08, interface 02) over a 1 MiB GPT image the test makes, and
/// a USB controller, xHCI (0c, 03, 30), at the slots `pci/tests/data/qemu-q35.md`
/// used, both on bus 0; and a PCI Express root port in slot 2 with a PCI
/// Express to PCI bridge behind it and the USB controller behind that, so
/// the walk follows a bridge and a bridge behind it, to buses 1 and 2. Bus
/// 0's MiB fits in the device area's first last-level table; bus 1's
/// crosses into a second, which bus 2's shares, so the three buses take one
/// frame. Then a second host bridge (QEMU's `pxb-pcie`, `1b36:000b`, in
/// slot 9) rooting bus 0x80, with a PCI Express root port there to bus
/// 0x81 and an NVMe controller behind it, as QEMU's monitor lists them: the
/// kernel cannot find root buses yet, so it names that host bridge on a
/// line of its own and walks neither bus. Then two sibling root ports
/// with NVMe on the first and USB on the second, and finally the root-bus
/// controller with a memory buffer. The address
/// registers' addresses are any.
fn pci_scenarios(kernel: &[u8]) -> Result<Vec<Scenario>> {
    let devices = pci_devices(kernel)?;
    let bridge = pci_scenario(
        "pci-bridge",
        kernel,
        &[
            "-device",
            "pcie-root-port,id=rp1,chassis=1,addr=0x2",
            "-device",
            "pcie-pci-bridge,id=pb1,bus=rp1",
            "-device",
            "qemu-xhci,bus=pb1,addr=0x1",
        ],
        &[
            DEFAULT_FUNCTIONS[0],
            DEFAULT_FUNCTIONS[1],
            "0000:00:02.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 \
             secondary=01 subordinate=02 bar0=m32:[hex]",
            DEFAULT_FUNCTIONS[2],
            DEFAULT_FUNCTIONS[3],
            DEFAULT_FUNCTIONS[4],
            "0000:01:00.0 vendor=0x1b36 device=0x000e class=0x060400 header=0x01 \
             secondary=02 subordinate=02 bar0=m64:[hex]",
            "0000:02:01.0 vendor=0x1b36 device=0x000d class=0x0c0330 header=0x00 \
             bar0=m64:[hex]",
        ],
        3,
        1,
    )?;
    let host_image = format!("{SCENARIO_DISKS}/pci-host-bridge.img");
    let host_drive = format!("if=none,id=nv1,format=raw,file={host_image}");
    let mut host = pci_scenario(
        "pci-host-bridge",
        kernel,
        &[
            "-device",
            "pxb-pcie,id=pxb1,bus_nr=0x80,bus=pcie.0,addr=0x9",
            "-device",
            "pcie-root-port,id=rpx,bus=pxb1,chassis=5",
            "-drive",
            &host_drive,
            "-device",
            "nvme,serial=bismuth1,drive=nv1,bus=rpx",
        ],
        &[
            DEFAULT_FUNCTIONS[0],
            DEFAULT_FUNCTIONS[1],
            "0000:00:09.0 vendor=0x1b36 device=0x000b class=0x060000 header=0x00",
            "HOST 0000:00:09.0 is another host bridge; any buses it roots are not walked",
            DEFAULT_FUNCTIONS[2],
            DEFAULT_FUNCTIONS[3],
            DEFAULT_FUNCTIONS[4],
        ],
        1,
        0,
    )?;
    host.image = Some(host_image);
    Ok(vec![
        devices,
        bridge,
        host,
        nvme_middle_bus(kernel)?,
        nvme_cmb(kernel)?,
        nvme_1k(kernel)?,
    ])
}

/// Walk the USB controller on bus two last. The driver must still reach
/// NVMe through its own mapping on bus one, not the first or last bus.
fn nvme_middle_bus(kernel: &[u8]) -> Result<Scenario> {
    let image = format!("{SCENARIO_DISKS}/nvme-middle-bus.img");
    let drive = format!("if=none,id=nv0,format=raw,readonly=on,file={image}");
    let mut run = pci_scenario(
        "nvme-middle-bus",
        kernel,
        &[
            "-device",
            "pcie-root-port,id=rp1,chassis=1,addr=0x2",
            "-device",
            "pcie-root-port,id=rp2,chassis=2,addr=0x3",
            "-drive",
            &drive,
            "-device",
            "nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,bus=rp1,addr=0x0",
            "-device",
            "qemu-xhci,bus=rp2,addr=0x0",
        ],
        &[
            DEFAULT_FUNCTIONS[0],
            DEFAULT_FUNCTIONS[1],
            "0000:00:02.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 \
             secondary=01 subordinate=01 bar0=m32:[hex]",
            "0000:00:03.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 \
             secondary=02 subordinate=02 bar0=m32:[hex]",
            DEFAULT_FUNCTIONS[2],
            DEFAULT_FUNCTIONS[3],
            DEFAULT_FUNCTIONS[4],
            "0000:01:00.0 vendor=0x1b36 device=0x0010 class=0x010802 header=0x00 bar0=m64:[hex]",
            "0000:02:00.0 vendor=0x1b36 device=0x000d class=0x0c0330 header=0x00 bar0=m64:[hex]",
        ],
        3,
        1,
    )?;
    with_nvme(&mut run, true, 3, 1)?;
    // Keep the root-bus boot's register, queue and GPT expectations.
    for line in &mut run.lines {
        if line.starts_with("BISMUTH KERNEL NVME ") || line.starts_with("BISMUTH KERNEL GPT ") {
            *line = line.replace("0000:00:05.0", "0000:01:00.0");
        }
    }
    run.image = Some(image);
    run.contents = Some(gpt_image::image);
    Ok(run)
}

/// The ordinary PCI disk boot, with stale completion entries written to
/// each batch of three frames before the driver takes it. Keep the admin
/// marker before ENABLE. Before the controller learns the I/O addresses,
/// the fixture checks each returned frame independently of the lender,
/// then reports how many it dirtied and how many read back entirely zero.
/// The driver prints the namespace only after the disk step returns.
fn stale_frames_scenario(stale: &[u8]) -> Result<Scenario> {
    let mut scenario = pci_scenarios(stale)?.remove(0);
    scenario.name = "nvme-stale-frames";
    let image = format!("{SCENARIO_DISKS}/nvme-stale-frames.img");
    for device in &mut scenario.devices {
        if device.starts_with("if=none,id=nv0,") {
            *device = format!("if=none,id=nv0,format=raw,file={image}");
        }
    }
    scenario.image = Some(image);
    let enable = line_starting(&scenario, "BISMUTH KERNEL NVME ENABLE ")?;
    scenario
        .lines
        .insert(enable, "BISMUTH KERNEL NVME STALE frames=3".to_string());
    let namespace = line_starting(&scenario, "BISMUTH KERNEL NVME NAMESPACE ")?;
    scenario.lines.insert(
        namespace,
        "BISMUTH KERNEL NVME STALE IO filled=3 zero=3".to_string(),
    );
    Ok(scenario)
}

/// `pci-devices` with other disks: `nvme-gpt-backup`, the image with one
/// bit of its primary header's checksum turned over, whose table the
/// kernel reads from the backup, saying the primary's header checksum is
/// wrong; and `nvme-no-table`, a blank 1 MiB, whose block 0 the kernel
/// finds blank and goes on. The third disk is the independent sfdisk
/// image, with 256 blocks of 4096 bytes and two partitions.
fn table_scenarios(kernel: &[u8]) -> Result<[Scenario; 3]> {
    let with_disk = |name: &'static str, contents: fn() -> Vec<u8>, table| -> Result<Scenario> {
        let mut scenario = pci_scenarios(kernel)?.remove(0);
        scenario.name = name;
        let image = format!("{SCENARIO_DISKS}/{name}.img");
        // Read-only, so that the firmware cannot mend the table before the
        // kernel reads it: QEMU's firmware writes the primary header back
        // from the backup when it finds the primary damaged (seen: the
        // image was the sound one, byte for byte, after a boot).
        for device in &mut scenario.devices {
            if device.starts_with("if=none,id=nv0,") {
                *device = format!("if=none,id=nv0,format=raw,readonly=on,file={image}");
            }
        }
        scenario.image = Some(image);
        scenario.contents = Some(contents);
        let first = line_starting(&scenario, "BISMUTH KERNEL GPT ")?;
        let last = line_starting(&scenario, "BISMUTH KERNEL NVME LEFT ")?;
        let lines = read_lines(0, table);
        scenario
            .lines
            .splice(first..=last, lines[2..].iter().cloned());
        Ok(scenario)
    };
    // Keep the queue and final state lines of the sound 512-byte disk.
    // The geometry and partition lines come from the sfdisk dump.
    let mut large = with_disk("nvme-4k", gpt_image::sfdisk_4k, Table::Primary)?;
    for device in &mut large.devices {
        if device.starts_with("nvme,") {
            *device = device.replace(
                "logical_block_size=512",
                "logical_block_size=4096,physical_block_size=4096",
            );
        }
    }
    let namespace = line_starting(&large, "BISMUTH KERNEL NVME NAMESPACE ")?;
    large.lines[namespace] = "BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 id=[1..=4294967293] \
        blocks=256 capacity=[1..=256] block=4096"
        .to_string();
    let first = line_starting(&large, "BISMUTH KERNEL GPT ")?;
    let left = line_starting(&large, "BISMUTH KERNEL NVME LEFT ")?;
    large.lines.splice(
        first..left,
        [
            "BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective \
         disk=6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172 entries=128 used=2 primary=ok backup=ok",
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=0 \
         type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B first=6 last=69 name=\"EFI system\"",
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=1 \
         type=0FC63DAF-8483-4772-8E79-3D69D8477DE4 first=70 last=219 name=\"Bismuth data\"",
        ]
        .map(str::to_string),
    );
    Ok([
        with_disk(
            "nvme-gpt-backup",
            gpt_image::image_with_bad_primary,
            Table::Backup,
        )?,
        with_disk("nvme-no-table", || vec![0u8; 1 << 20], Table::Blank)?,
        large,
    ])
}

/// The kernel file built with its `frames-no-room` feature, `cut`, which
/// cuts every usable region to 4 pages before planning the frame tracker:
/// started like the normal kernel up to its ACPI line, then the error line
/// saying no range holds the block, whose pages fall in the machine's
/// range, and QEMU exits with the kernel's failure code.
fn no_room_scenario(cut: &[u8]) -> Result<Scenario> {
    let (fewest, most) = SMALL.block;
    let last = format!(
        "BISMUTH KERNEL FRAMES ERROR: no usable range holds the copy of the regions and the \
         bitmap, pages: [{fewest}..={most}]"
    );
    let mut scenario = with_acpi(
        started("frames-no-room", cut, &last, KERNEL_FAILURE_EXIT)?,
        1,
    );
    scenario.absent.push(KERNEL_MARKER.to_string());
    Ok(scenario)
}

/// Where the boot images built with the ACPI test features are kept for
/// their scenarios.
const NO_ACPI_BOOT: &str = "target/boot-no-acpi/BOOTX64.EFI";
const MOVED_ACPI_BOOT: &str = "target/boot-moved-acpi/BOOTX64.EFI";
const UNLISTED_ACPI_BOOT: &str = "target/boot-unlisted-acpi/BOOTX64.EFI";
const RAM_ACPI_BOOT: &str = "target/boot-ram-acpi/BOOTX64.EFI";
const DAMAGED_MADT_BOOT: &str = "target/boot-damaged-madt/BOOTX64.EFI";
const MOVED_TABLE_BOOT: &str = "target/boot-moved-table/BOOTX64.EFI";
const DAMAGED_MCFG_BOOT: &str = "target/boot-damaged-mcfg/BOOTX64.EFI";
const DAMAGED_MADT_COPY_BOOT: &str = "target/boot-damaged-madt-copy/BOOTX64.EFI";
const DAMAGED_HPET_BOOT: &str = "target/boot-damaged-hpet/BOOTX64.EFI";
const UNREADABLE_TABLES_BOOT: &str = "target/boot-unreadable-tables/BOOTX64.EFI";

/// The addresses of `kernel`'s one executable segment.
fn kernel_code(kernel: &[u8]) -> Result<Range<u64>> {
    let elf = bismuth_elf::Elf::parse(kernel)
        .map_err(|error| format!("the ELF reader rejected the kernel: {error:?}"))?;
    let mut code = elf
        .segments()
        .filter(|segment| segment.memory_size > 0 && segment.flags.execute);
    match (code.next(), code.next()) {
        (Some(segment), None) => Ok(segment.address..segment.address + segment.memory_size),
        _ => Err("the kernel needs exactly one executable segment".into()),
    }
}

/// Where the boot image built with `move-physical-map` is kept for its
/// scenario.
const MOVED_MAP_BOOT: &str = "target/boot-moved-map/BOOTX64.EFI";

/// Where the boot image built with `damage-physical-map` is kept for its
/// scenario.
const DAMAGED_MAP_BOOT: &str = "target/boot-damaged-map/BOOTX64.EFI";

/// Where the boot image built with `damage-handoff` is kept for its
/// scenario.
const DAMAGED_BOOT: &str = "target/boot-damaged/BOOTX64.EFI";
const LEGACY_BOOT: &str = "target/boot-legacy/BOOTX64.EFI";

/// The processor model for the scenario without no-execute pages.
const NO_EXECUTE_CPU: &str = "qemu64,-nx";

/// Builds the boot stage and the kernel with `qemu-exit`, runs every boot
/// scenario and fails if any did not behave as expected. After the
/// scenarios of the real kernel file come one with a kernel file built to
/// panic, one with a boot image built to damage the hand-off structure,
/// and one per deliberate fault, each with a kernel file of its own.
///
/// Before booting, it fails if the documents' count of scenarios is not
/// the number it runs ([`check_scenario_counts`]). Once every scenario has
/// passed, it compares their stack figures with `snapshots/stack.txt`, or
/// with `update` stores them there.
///
/// A panic stops the QEMU process running, if any (see [`CHILDREN`]).
fn test(update: bool) -> Result<()> {
    stop_children_on_panic();
    boot_scenarios(update)
}

// Only the isolated test helper replaces the expensive boot workload.
#[cfg(test)]
type BootWorkload = fn(bool) -> Result<()>;

#[cfg(test)]
thread_local! {
    static BOOT_WORKLOAD: std::cell::Cell<Option<BootWorkload>> =
        const { std::cell::Cell::new(None) };
}

/// Builds and boots the boot scenarios, as [`test`] says, without a panic
/// hook of its own: `check` runs it with its own.
fn boot_scenarios(update: bool) -> Result<()> {
    #[cfg(test)]
    if let Some(workload) = BOOT_WORKLOAD.get() {
        return workload(update);
    }
    let damaged = root().join(DAMAGED_BOOT);
    copy_file(&build_boot(&["qemu-exit", "damage-handoff"])?, &damaged)?;
    let legacy = root().join(LEGACY_BOOT);
    copy_file(&build_boot(&["qemu-exit", "legacy-handoff"])?, &legacy)?;
    let damaged_map = root().join(DAMAGED_MAP_BOOT);
    copy_file(
        &build_boot(&["qemu-exit", "damage-physical-map"])?,
        &damaged_map,
    )?;
    let moved_map = root().join(MOVED_MAP_BOOT);
    copy_file(
        &build_boot(&["qemu-exit", "move-physical-map"])?,
        &moved_map,
    )?;
    let mut acpi_boots = Vec::new();
    for (feature, path) in [
        ("drop-acpi-root", NO_ACPI_BOOT),
        ("move-acpi-root", MOVED_ACPI_BOOT),
        ("unlisted-acpi-root", UNLISTED_ACPI_BOOT),
        ("ram-acpi-root", RAM_ACPI_BOOT),
        ("damage-madt", DAMAGED_MADT_BOOT),
    ] {
        let path = root().join(path);
        copy_file(&build_boot(&["qemu-exit", feature])?, &path)?;
        acpi_boots.push(path);
    }
    let moved_table = root().join(MOVED_TABLE_BOOT);
    copy_file(
        &build_boot(&["qemu-exit", "move-listed-table"])?,
        &moved_table,
    )?;
    let damaged_mcfg = root().join(DAMAGED_MCFG_BOOT);
    copy_file(&build_boot(&["qemu-exit", "damage-mcfg"])?, &damaged_mcfg)?;
    let damaged_madt_copy = root().join(DAMAGED_MADT_COPY_BOOT);
    copy_file(
        &build_boot(&["qemu-exit", "damage-madt-copy"])?,
        &damaged_madt_copy,
    )?;
    let damaged_hpet = root().join(DAMAGED_HPET_BOOT);
    copy_file(&build_boot(&["qemu-exit", "damage-hpet"])?, &damaged_hpet)?;
    let unreadable = root().join(UNREADABLE_TABLES_BOOT);
    copy_file(
        &build_boot(&["qemu-exit", "unreadable-tables"])?,
        &unreadable,
    )?;
    build(true)?;
    let kernel = fs::read(kernel_image())
        .map_err(|error| format!("could not read the kernel file: {error}"))?;
    let panicking = build_kernel(&["qemu-exit", "panic-at-entry"])?;
    let panicking = fs::read(&panicking)
        .map_err(|error| format!("could not read the panicking kernel file: {error}"))?;
    let mut all = scenarios(&kernel)?;
    all.push(panic_scenario(&panicking)?);
    all.push(damaged_handoff_scenario(&kernel, damaged)?);
    all.push(legacy_handoff_scenario(&kernel, legacy)?);
    all.push(damaged_map_scenario(&kernel, damaged_map)?);
    all.push(moved_map_scenario(&kernel, moved_map)?);
    all.push(with_frames(
        with_acpi(
            started_on(
                "large-memory",
                &kernel,
                KERNEL_MARKER,
                KERNEL_SUCCESS_EXIT,
                &LARGE,
            )?,
            1,
        ),
        &LARGE,
    ));
    all.push(processors_scenario(&kernel)?);
    all.push(listed_table_skipped_scenario(&kernel, moved_table)?);
    all.push(mcfg_refused_scenario(&kernel, damaged_mcfg)?);
    all.push(madt_copy_refused_scenario(&kernel, damaged_madt_copy)?);
    all.push(skip_lines_limited_scenario(&kernel, unreadable)?);
    all.push(no_hpet_scenario(&kernel)?);
    all.push(hpet_refused_scenario(&kernel, damaged_hpet)?);
    all.push(no_clock_scenario(&kernel)?);
    all.extend(pci_scenarios(&kernel)?);
    all.extend(table_scenarios(&kernel)?);
    all.push(no_display_scenario(&kernel)?);
    all.push(ramfb_scenario(&kernel)?);
    let waiting = build_kernel(&["qemu-exit", "wait-at-end"])?;
    let waiting = fs::read(&waiting)
        .map_err(|error| format!("could not read the wait-at-end kernel file: {error}"))?;
    all.push(screen_scenario(&waiting)?);
    let scrolling = build_kernel(&["qemu-exit", "screen-scroll"])?;
    let scrolling = fs::read(&scrolling)
        .map_err(|error| format!("could not read the screen-scroll kernel file: {error}"))?;
    all.push(screen_scroll_scenario(&scrolling)?);
    let shown_fault = DELIBERATE_FAULTS
        .iter()
        .find(|fault| fault.feature == "fault-invalid-opcode")
        .ok_or("no fault-invalid-opcode scenario")?;
    let waiting = build_kernel(&["qemu-exit", "wait-at-end", shown_fault.feature])?;
    let waiting = fs::read(&waiting)
        .map_err(|error| format!("could not read the wait-at-end fault kernel file: {error}"))?;
    all.push(screen_fault_scenario(shown_fault, &waiting)?);
    fs::create_dir_all(root().join(SCREEN_CAPTURES))
        .map_err(|error| format!("could not create {SCREEN_CAPTURES}: {error}"))?;
    let stale = build_kernel(&["qemu-exit", "nvme-stale-frames"])?;
    let stale = fs::read(&stale)
        .map_err(|error| format!("could not read the nvme-stale-frames kernel file: {error}"))?;
    all.push(stale_frames_scenario(&stale)?);
    let file = build_kernel(&["nvme-test-file"])?;
    let file = fs::read(&file)
        .map_err(|error| format!("could not read the nvme-test-file kernel file: {error}"))?;
    all.extend(file_image::scenarios(&file)?);
    let console = build_kernel(&["nvme-test-console"])?;
    let console = fs::read(console)
        .map_err(|error| format!("could not read the nvme-test-console kernel file: {error}"))?;
    all.push(file_image::console(&console)?);
    let cut = build_kernel(&["qemu-exit", "frames-no-room"])?;
    let cut = fs::read(&cut)
        .map_err(|error| format!("could not read the frames-no-room kernel file: {error}"))?;
    all.push(no_room_scenario(&cut)?);
    let masked = build_kernel(&["qemu-exit", "timer-masked"])?;
    let masked = fs::read(&masked)
        .map_err(|error| format!("could not read the timer-masked kernel file: {error}"))?;
    all.push(timer_masked_scenario(&masked)?);
    let [none, moved, unlisted, ram, damaged] = <[PathBuf; 5]>::try_from(acpi_boots)
        .map_err(|_| "five ACPI boot images were built".to_string())?;
    all.extend(acpi_error_scenarios(
        &kernel, none, moved, unlisted, ram, damaged,
    )?);
    for fault in &DELIBERATE_FAULTS {
        let file = build_kernel(&["qemu-exit", fault.feature])?;
        let file = fs::read(&file).map_err(|error| {
            format!("could not read the {} kernel file: {error}", fault.feature)
        })?;
        all.push(fault_scenario(fault, &file)?);
    }
    check_scenario_counts(all.len(), DELIBERATE_FAULTS.len())?;
    run_scenarios(all, update, |scenario| {
        let disk = scenario_disk(scenario)?;
        let picture_path = format!("{SCREEN_CAPTURES}/{}.ppm", scenario.name);
        boot(
            &disk,
            scenario.cpu,
            scenario.memory,
            scenario.processors,
            scenario.no_display,
            scenario.ramfb,
            scenario
                .capture
                .map(|marker| (marker, picture_path.as_str())),
            scenario.machine,
            &scenario.devices,
            scenario.name == file_image::CONSOLE,
        )
    })
}

// Host tests replace the boot, keeping the same post-boot checks and ordering.
fn run_scenarios(
    all: Vec<Scenario>,
    update: bool,
    mut run: impl FnMut(&Scenario) -> Result<Booted>,
) -> Result<()> {
    let total = all.len();
    let mut measured = figures::Measured::new();
    let mut failed = Vec::new();
    for scenario in all {
        let started = Instant::now();
        let Booted {
            status,
            serial,
            picture,
        } = run(&scenario)?;
        if matches!(
            scenario.name,
            "nvme-file"
                | "nvme-file-moved"
                | "nvme-file-missing"
                | "nvme-file-error"
                | "nvme-file-bad-primary"
                | "nvme-file-bad-backup"
                | "nvme-file-chain"
                | file_image::CONSOLE
                | "nvme-middle-bus"
                | "nvme-cmb"
                | "nvme-1k"
        ) {
            let path = scenario
                .image
                .as_ref()
                .ok_or("missing read-only test disk")?;
            let original = scenario.contents.ok_or("missing read-only test contents")?();
            if fs::read(root().join(path)).map_err(|e| format!("could not check {path}: {e}"))?
                != original
            {
                return Err(format!("read-only test disk changed: {path}"));
            }
        }
        let seconds = started.elapsed().as_secs_f32();
        let failure = boot_failure(&scenario, status, &serial)
            .or_else(|| picture.and_then(|picture| screen_failure(&scenario, &serial, picture)));
        if let Some(reason) = failure {
            eprintln!(
                "boot scenario {} FAILED after {seconds:.1} s: {reason}\n\
                 --- serial output ---\n{}\n--- end ---",
                scenario.name,
                serial.trim_end()
            );
            failed.push(scenario.name);
            continue;
        }
        println!(
            "boot scenario {} passed in {seconds:.1} s, exit code {}:",
            scenario.name, scenario.exit_code
        );
        // The lines as printed, so a range or a `?` shows the real value.
        let seen = seen_lines(&scenario.lines, &serial).unwrap_or_default();
        for line in &seen {
            println!("  {line}");
        }
        measured.insert(scenario.name.to_string(), figures::stack_figures(&seen));
        if scenario.fault.is_some() {
            let mut lines = serial.lines().map(|line| line.trim_end_matches('\r'));
            if let Some(line) = lines.find(|line| line.starts_with(FAULT_MARKER)) {
                println!("  {line}");
            }
        }
    }
    if failed.is_empty() {
        println!("{total} boot scenarios passed");
    }
    let path = root().join(figures::STORED);
    let stored = match fs::read_to_string(&path) {
        Ok(text) => figures::Stored::Text(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => figures::Stored::Missing,
        Err(error) => figures::Stored::Unreadable(error.to_string()),
    };
    match figures::after_run(&failed, &measured, update, &stored) {
        figures::Outcome::Write(text) => {
            fs::write(&path, text)
                .map_err(|error| format!("could not write {}: {error}", figures::STORED))?;
            println!("stack figures stored in {}", figures::STORED);
            Ok(())
        }
        figures::Outcome::Matches => {
            println!("stack figures match {}", figures::STORED);
            Ok(())
        }
        figures::Outcome::Fail(message) => Err(message),
    }
}

/// The documents that state how many boot scenarios there are.
const SCENARIO_COUNT_DOCUMENTS: [&str; 2] = ["docs/testing.md", "docs/boot.md"];

/// Fails, naming each, if a document in [`SCENARIO_COUNT_DOCUMENTS`] does
/// not state `total` scenarios, `faults` of them fault scenarios
/// ([`figures::count_problems`]).
fn check_scenario_counts(total: usize, faults: usize) -> Result<()> {
    let mut problems = Vec::new();
    for name in SCENARIO_COUNT_DOCUMENTS {
        let text = fs::read_to_string(root().join(name))
            .map_err(|error| format!("could not read {name}: {error}"))?;
        problems.extend(figures::count_problems(name, &text, total, faults));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the documents' count of boot scenarios is wrong:\n{}",
            problems.join("\n")
        ))
    }
}

/// Where the boot test keeps the pictures of QEMU's screen it captures,
/// one PPM file per scenario that captures one, named after it, and, when
/// one differs from what was expected, the expected picture beside it.
const SCREEN_CAPTURES: &str = "target/screen";

/// Says why the picture of the screen a scenario captured, `picture` (or
/// why there is none), is not the kernel's lines in `serial` as the
/// `display` library's reading console renders them in QEMU's mode at the
/// kernel's scale and colours, pixel for pixel (`screen::render`); or `None` if it is. On a difference the
/// expected picture is written beside the captured one.
fn screen_failure(scenario: &Scenario, serial: &str, picture: Result<Vec<u8>>) -> Option<String> {
    let compared = picture.and_then(|bytes| {
        let seen = screen::read_ppm(&bytes)?;
        let text = screen::kernel_text(serial, TABLES_MARKER)
            .map(|text| as_drawn(&text))
            .ok_or("the serial output has no kernel lines to render")?;
        let expected = screen::render(&screen::mode(QEMU_WIDTH, QEMU_HEIGHT), &text)?;
        screen::compare(&seen, &expected).inspect_err(|_| {
            let path = root().join(format!("{SCREEN_CAPTURES}/{}-expected.ppm", scenario.name));
            let _ = fs::write(path, screen::ppm(&expected));
        })
    });
    compared
        .err()
        .map(|reason| format!("the screen is not the kernel's lines: {reason}"))
}

/// The kernel's text as the screen shows it. Before the `SCREEN` line,
/// the kernel offers each completed line or full line-buffer chunk to its
/// early buffer. It replays the whole characters that fit, ending a cut
/// row with a newline. From the screen line on, it draws what is printed.
fn as_drawn(text: &str) -> String {
    let at = if text.starts_with(SCREEN_LINE) {
        Some(0)
    } else {
        text.find(&format!("\n{SCREEN_LINE}")).map(|at| at + 1)
    };
    let Some(at) = at else {
        return text.to_string();
    };
    let mut early = kernel_screen::Early::new();
    let mut line = kernel_screen::Line::new();
    line.push(&text[..at], &mut |piece| early.push(piece));
    let mut drawn = String::new();
    early.replay(&mut |piece| drawn.push_str(piece));
    drawn.push_str(&text[at..]);
    drawn
}

/// The start of the kernel's screen line, printed once the early text is
/// on the screen.
const SCREEN_LINE: &str = "BISMUTH KERNEL SCREEN ";

/// Lays out the scenario's disk: the boot image from `target/esp`, and its
/// kernel file if it has one. Returns the folder, relative to the root.
fn scenario_disk(scenario: &Scenario) -> Result<String> {
    let disk = format!("{SCENARIO_DISKS}/{}", scenario.name);
    let dir = root().join(&disk);
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .map_err(|error| format!("could not clear {}: {error}", dir.display()))?;
    }
    let efi = dir.join("EFI");
    let boot = scenario.boot.clone().unwrap_or_else(boot_image);
    copy_file(&boot, &efi.join("BOOT").join("BOOTX64.EFI"))?;
    if let Some(kernel) = &scenario.kernel {
        let folder = efi.join("BISMUTH");
        fs::create_dir_all(&folder)
            .map_err(|error| format!("could not create {}: {error}", folder.display()))?;
        fs::write(folder.join("KERNEL.ELF"), kernel)
            .map_err(|error| format!("could not write the kernel into {disk}: {error}"))?;
    }
    if let Some(image) = &scenario.image {
        let bytes = scenario
            .contents
            .map_or_else(|| vec![0u8; 1 << 20], |make| make());
        fs::write(root().join(image), bytes)
            .map_err(|error| format!("could not write {image}: {error}"))?;
    }
    Ok(disk)
}

/// What the firmware in QEMU (OVMF) prints on the serial port when the
/// processor raises an exception it handles, such as a page fault in the
/// kernel, before it stops the processor for good.
const FIRMWARE_EXCEPTION: &str = "!!!! X64 Exception Type";

/// The processor may already have stopped, so the last line need not
/// have a newline. The marker in the middle of a line is ordinary text.
fn firmware_exception(serial: &[u8]) -> Option<&[u8]> {
    serial
        .split(|&byte| byte == b'\n')
        .find(|line| line.starts_with(FIRMWARE_EXCEPTION.as_bytes()))
}

/// Says why a boot that ended with exit code `status` (`None` for a hang)
/// and printed `serial` does not meet `scenario`, or `None` if it does.
fn boot_failure(scenario: &Scenario, status: Option<i32>, serial: &str) -> Option<String> {
    let Some(code) = status else {
        if let Some(line) = firmware_exception(serial.as_bytes()) {
            return Some(format!(
                "the firmware reported a processor exception and QEMU was stopped: {}",
                String::from_utf8_lossy(line).trim_end()
            ));
        }
        return Some(format!(
            "QEMU did not exit within {} seconds",
            BOOT_TIMEOUT.as_secs()
        ));
    };
    if code != scenario.exit_code {
        return Some(format!(
            "QEMU exited with code {code}, expected {}",
            scenario.exit_code
        ));
    }
    // A run-map target must come from proof completed before the fault.
    let evidence = if scenario
        .fault
        .as_ref()
        .is_some_and(|fault| fault.proof_frame)
    {
        let end = serial
            .split_inclusive('\n')
            .take_while(|line| !line.starts_with(FAULT_MARKER))
            .map(str::len)
            .sum();
        &serial[..end]
    } else {
        serial
    };
    let mut named = Named::new();
    if let Err(reason) = seen_lines_named(&scenario.lines, evidence, &mut named) {
        return Some(reason);
    }
    // The ordered matcher allows intervening output. A directory listing
    // must also exclude any extra entries, even when the disk was refused.
    if scenario.name.starts_with("nvme-file") {
        let dialogue = |line: &&str| {
            line.starts_with("BISMUTH KERNEL DIR ")
                || (scenario.name == file_image::CONSOLE
                    && (line.starts_with("BISMUTH KERNEL CONSOLE ")
                        || line.starts_with("BISMUTH KERNEL FILE partition=")
                        || line.starts_with("BISMUTH KERNEL FILE DATA ")
                        || line.starts_with("BISMUTH KERNEL FILE ERROR:")))
        };
        let listed = serial
            .lines()
            .map(|line| line.trim_end_matches('\r'))
            .filter(dialogue);
        let expected = scenario.lines.iter().map(String::as_str).filter(dialogue);
        if listed.ne(expected) {
            return Some("unexpected directory listing on the test disk".into());
        }
    }
    let mut all = serial.lines().map(|line| line.trim_end_matches('\r'));
    if let Some(line) = all.find(|line| {
        scenario.absent.iter().any(|absent| absent == line)
            || scenario
                .absent_prefixes
                .iter()
                .any(|prefix| line.starts_with(prefix))
    }) {
        return Some(format!("serial output contained {line:?}"));
    }
    let fault = scenario.fault.as_ref()?;
    let mut all = serial.lines().map(|line| line.trim_end_matches('\r'));
    match all.find(|line| line.starts_with(FAULT_MARKER)) {
        Some(line) => fault.mismatch(line, &named),
        None => Some(format!(
            "serial output did not contain a {FAULT_MARKER:?}line"
        )),
    }
}

/// The lines of `serial` that are the `expected` lines in order (see
/// [`line_matches_named`]), each the first match after the one before, or
/// why there are none.
fn seen_lines<'s>(
    expected: &[String],
    serial: &'s str,
) -> std::result::Result<Vec<&'s str>, String> {
    seen_lines_named(expected, serial, &mut Named::new())
}

/// Matches the expected lines while keeping their evidence for fault checks.
fn seen_lines_named<'s>(
    expected: &[String],
    serial: &'s str,
    named: &mut Named,
) -> std::result::Result<Vec<&'s str>, String> {
    let mut printed = serial.split_inclusive('\n');
    let mut seen = Vec::new();
    for line in expected {
        // The mirror waits for the newline to draw the last buffered piece.
        let found = printed.find_map(|raw| {
            let text = raw.trim_end_matches(['\r', '\n']);
            if line == KERNEL_MARKER && !raw.ends_with('\n') {
                return None;
            }
            line_matches_named(line, text, named).then_some(text)
        });
        match found {
            Some(found) => seen.push(found),
            None => return Err(format!("serial output did not contain {line:?} in order")),
        }
    }
    Ok(seen)
}

/// What a boot gave: QEMU's exit code, or `None` if it ran past
/// [`BOOT_TIMEOUT`] or was stopped by a signal; the serial output; and for
/// a boot that captures the screen, the picture's bytes or why there is
/// none.
struct Booted {
    status: Option<i32>,
    serial: String,
    picture: Option<Result<Vec<u8>>>,
}

/// Boots the folder `disk` in QEMU with no window and `memory` (its `-m`),
/// imitating processor model `cpu` if one is given, with `processors` (its
/// `-smp`) if given, with `no_display` on a machine with no display device
/// (`-vga none`), with `ramfb` with only QEMU's `ramfb` device (`-vga none
/// -device ramfb`), with the q35 machine's options `machine` if given, and
/// with the QEMU arguments `devices` for the devices it adds. With
/// `capture`, a line start and a file under the repository root: once the
/// serial output has a whole line starting so, takes a picture of the
/// screen through QEMU's monitor into that file (once it has stopped
/// changing) and ends QEMU, which then exits with 0.
#[allow(clippy::too_many_arguments)]
fn boot(
    disk: &str,
    cpu: Option<&str>,
    memory: &str,
    processors: Option<&str>,
    no_display: bool,
    ramfb: bool,
    capture: Option<(&str, &str)>,
    machine: Option<&str>,
    devices: &[String],
    console: bool,
) -> Result<Booted> {
    let prepare = || -> Result<_> {
        let mut qemu = qemu_command(disk, memory)?;
        qemu.args(devices);
        if let Some(cpu) = cpu {
            qemu.args(["-cpu", cpu]);
        }
        if let Some(processors) = processors {
            qemu.args(["-smp", processors]);
        }
        if no_display {
            qemu.args(["-vga", "none"]);
        }
        if ramfb {
            qemu.args(["-vga", "none", "-device", "ramfb"]);
        }
        let listener = match capture {
            Some(_) => {
                let listener = screen::Listener::new()?;
                qemu.args(listener.qemu_args()?);
                Some(listener)
            }
            None => None,
        };
        if let Some(machine) = machine {
            qemu.args(["-machine", machine]);
        }
        qemu.args(["-serial", "stdio", "-display", "none", "-no-reboot"])
            .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
        Ok((qemu, listener))
    };
    #[cfg(not(test))]
    let (mut qemu, listener) = prepare()?;
    #[cfg(test)]
    let (mut qemu, listener) = check_tests::BOOT_COMMAND_OVERRIDE.with(|replacement| {
        match replacement.borrow_mut().take() {
            Some(command) => Ok((command, None)),
            None => prepare(),
        }
    })?;
    qemu.stdin(if console {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped());

    let (id, stdout) = CHILDREN
        .spawn(&mut qemu)
        .map_err(|error| format!("could not start QEMU: {error}"))?;
    #[cfg(test)]
    check_tests::BOOT_REGISTERED_OBSERVER.with(|observer| {
        if let Some(observer) = observer.borrow_mut().take() {
            observer(id);
        }
    });
    let Some(mut stdout) = stdout else {
        CHILDREN.stop(id);
        return Err("QEMU was started without its output piped".into());
    };
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let captured = Arc::clone(&captured);
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            // A read error only shortens the captured output; the checks
            // below still decide the result.
            while let Ok(read @ 1..) = stdout.read(&mut chunk) {
                if let Ok(mut bytes) = captured.lock() {
                    bytes.extend_from_slice(&chunk[..read]);
                }
            }
        })
    };
    let faulted = || {
        captured
            .lock()
            .is_ok_and(|bytes| firmware_exception(&bytes).is_some())
    };

    let mut monitor = match &listener {
        Some(listener) => match listener.accept(Duration::from_secs(30)) {
            Ok(monitor) => Some(monitor),
            Err(error) => {
                CHILDREN.stop(id);
                return Err(error);
            }
        },
        None => None,
    };
    // A whole line of the serial output starting with the capture's
    // marker.
    let marked = |marker: &str| {
        captured.lock().is_ok_and(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split('\n')
                .rev()
                .skip(1)
                .any(|line| line.starts_with(marker))
        })
    };
    // Take the pipe out of the registry before writing. The entire script
    // is shorter than a pipe buffer, even if the guest stops reading.
    let mut input = CHILDREN
        .list()
        .iter_mut()
        .find(|child| child.id() == id)
        .and_then(|child| child.stdin.take());
    let mut sent = 0;
    let mut picture = None;
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let status = loop {
        if let (Some((marker, path)), Some(open), None) = (capture, monitor.as_mut(), &picture)
            && marked(marker)
        {
            picture = Some(open.settled_screendump(&root(), path, Duration::from_millis(300), 20));
            open.quit();
        }
        match CHILDREN.try_wait(id) {
            Ok(Some(status)) => break status.code(),
            // The firmware's handler stops the processor for good after
            // its report, so waiting longer would only reach the limit.
            Ok(None) if Instant::now() >= deadline || faulted() => {
                CHILDREN.stop(id);
                break None;
            }
            Ok(None) => {
                if let Some(pipe) = &mut input
                    && let Some(command) = file_image::COMMANDS.get(sent)
                    && captured
                        .lock()
                        .is_ok_and(|bytes| file_image::prompted(&bytes, sent))
                {
                    if let Err(error) = pipe.write_all(command) {
                        CHILDREN.stop(id);
                        return Err(format!("could not send console command: {error}"));
                    }
                    sent += 1;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                CHILDREN.stop(id);
                return Err(format!("could not wait for QEMU: {error}"));
            }
        }
    };
    let _ = reader.join();
    if console && status == Some(65) && sent != file_image::COMMANDS.len() {
        return Err(format!("QEMU exited after only {sent} console commands"));
    }
    let bytes = captured
        .lock()
        .map(|bytes| bytes.clone())
        .unwrap_or_default();
    let picture = capture.map(|(marker, _)| {
        picture.unwrap_or_else(|| Err(format!("no line starting {marker:?} to capture after")))
    });
    Ok(Booted {
        status,
        serial: String::from_utf8_lossy(&bytes).into_owned(),
        picture,
    })
}

/// How a step of `check` that did not pass ended.
#[derive(Debug, PartialEq)]
enum Stop {
    /// The step ran and failed, for this reason.
    Failed(String),
    /// The step needs QEMU, which is not installed. Says where it looked.
    QemuMissing(String),
}

/// What a step of `check` returns: a note for its summary line, empty for
/// none, or how it stopped.
type Outcome = std::result::Result<String, Stop>;

/// One step of `check`: its name, and what it runs.
type Step = (&'static str, Action);

/// What a step of `check` runs, as data a test can compare.
#[derive(Clone, Debug, PartialEq)]
enum Action {
    /// `cargo` with these arguments, from the repository root; no note.
    Cargo(Vec<&'static str>),
    /// One of `check`'s own rules, run as [`run_rule`] says.
    Own(Rule),
}

/// The rules `check` runs with code of its own.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rule {
    /// The feature map names what exists ([`check_map`]).
    Map,
    /// The footprint report matches the stored one ([`check_snapshot`]).
    Footprint,
    /// The kernel file passes the ELF reader and the placement rules, and
    /// its full and lean files load the same pages ([`check_kernel`]).
    KernelFile,
    /// The kernel built in a copy of the repository has the same bytes
    /// ([`check_reproducible`]).
    ReproducibleKernelFile,
    /// The boot scenarios pass in QEMU ([`boot_scenarios`]), if QEMU is
    /// installed ([`look_for_qemu`]).
    BootTest,
}

/// The functions [`run_rule`] calls, one per part of a [`Rule`], so that a
/// test can put others in their place.
#[derive(Clone, Copy)]
struct Rules {
    map: fn() -> Result<usize>,
    footprint: fn() -> Result<()>,
    kernel_file: fn() -> Result<()>,
    reproducible_kernel_file: fn() -> Result<String>,
    look_for_qemu: fn() -> Result<PathBuf>,
    boot_test: fn(bool) -> Result<()>,
}

/// The functions `check` runs its own rules with.
const RULES: Rules = Rules {
    map: check_map,
    footprint: check_snapshot,
    kernel_file: check_kernel,
    reproducible_kernel_file: check_reproducible,
    look_for_qemu,
    boot_test: boot_scenarios,
};

/// Runs `rule` with the functions in `rules`.
fn run_rule(rule: Rule, rules: &Rules) -> Outcome {
    match rule {
        Rule::Map => (rules.map)()
            .map(|count| format!("{count} paths"))
            .map_err(Stop::Failed),
        Rule::Footprint => passed((rules.footprint)()),
        Rule::KernelFile => passed((rules.kernel_file)()),
        Rule::ReproducibleKernelFile => (rules.reproducible_kernel_file)().map_err(Stop::Failed),
        Rule::BootTest => match (rules.look_for_qemu)() {
            // Compare the stack figures, never store them.
            Ok(_) => passed((rules.boot_test)(false)),
            Err(looked) => Err(Stop::QemuMissing(looked)),
        },
    }
}

/// A step ready to run: its name, and the code that runs it.
type Runnable<'a> = (&'static str, Box<dyn FnOnce() -> Outcome + 'a>);

/// The step `name`, which runs `action`, ready to run with `rules`.
fn runnable(name: &'static str, action: Action, rules: Rules) -> Runnable<'static> {
    #[cfg(test)]
    if let Some(run) = check_tests::intercept_runnable(name, &action, rules) {
        return run;
    }
    let run: Box<dyn FnOnce() -> Outcome> = match action {
        Action::Cargo(args) => Box::new(move || {
            let what = format!("cargo {}", args.join(" "));
            passed(run_checked(cargo().args(&args), &what))
        }),
        Action::Own(rule) => Box::new(move || run_rule(rule, &rules)),
    };
    (name, run)
}

/// The step `check` is running, for the panic hook it installs.
static CURRENT_STEP: Mutex<&str> = Mutex::new("");

/// The child processes [`boot`] has started and not yet seen end. With
/// `panic = "abort"`, nothing is dropped on a panic, so without this a QEMU
/// process would outlive xtask, still running a boot nobody waits for; the
/// panic hooks of `test` and `check` stop these.
static CHILDREN: Children = Children::new();

/// Child processes kept where a panic hook can stop them.
struct Children(Mutex<Vec<Child>>);

impl Children {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// The list, even if a thread panicked while holding it.
    fn list(&self) -> MutexGuard<'_, Vec<Child>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts `command` and keeps the child until it is seen to end or is
    /// stopped. Returns its process id and its output, if piped.
    fn spawn(&self, command: &mut Command) -> std::io::Result<(u32, Option<ChildStdout>)> {
        let mut child = command.spawn()?;
        let stdout = child.stdout.take();
        let id = child.id();
        self.list().push(child);
        Ok((id, stdout))
    }

    /// How the child `id` ended, or `None` while it runs. A child that has
    /// ended is no longer kept.
    fn try_wait(&self, id: u32) -> std::io::Result<Option<ExitStatus>> {
        let mut list = self.list();
        let at = list
            .iter()
            .position(|child| child.id() == id)
            .ok_or_else(|| std::io::Error::other(format!("process {id} is not kept")))?;
        let status = list[at].try_wait()?;
        if status.is_some() {
            // Already waited for, by `try_wait`.
            list.retain(|child| child.id() != id);
        }
        Ok(status)
    }

    /// Stops the child `id`, if it is kept, and waits for it to end.
    fn stop(&self, id: u32) {
        let mut list = self.list();
        if let Some(at) = list.iter().position(|child| child.id() == id) {
            let _ = stop_child(list.remove(at));
        }
    }

    /// Stops every child kept and waits for each to end, returning their
    /// ids and how each ended. For a panic hook: if the panicking thread
    /// holds the list, it stops none rather than wait for itself forever.
    fn stop_all(&self) -> Vec<(u32, std::io::Result<ExitStatus>)> {
        let mut list = match self.0.try_lock() {
            Ok(list) => list,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Vec::new(),
        };
        list.drain(..)
            .map(|child| (child.id(), stop_child(child)))
            .collect()
    }
}

/// Stops `child` and waits for it to end. Killing can only fail if it has
/// just ended by itself, which the wait then reports.
fn stop_child(mut child: Child) -> std::io::Result<ExitStatus> {
    let _ = child.kill();
    child.wait()
}

/// Installs a panic hook that, after the usual report, stops the children
/// in [`CHILDREN`], for a command that boots QEMU.
fn stop_children_on_panic() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        CHILDREN.stop_all();
    }));
}

/// What `check`'s panic hook does but print and exit, for a panic with
/// `payload` while `current` names the step running: stops the `children`,
/// then returns the lines that end the check.
fn check_panic(
    current: &Mutex<&str>,
    children: &Children,
    payload: &(dyn std::any::Any + Send),
) -> Vec<String> {
    let stopped = children.stop_all();
    #[cfg(test)]
    check_tests::PANIC_CLEANUP_OBSERVER.with(|observer| {
        if let Some(observer) = observer.borrow().as_ref() {
            observer(&stopped);
        }
    });
    drop(stopped);
    let name = current.lock().map(|name| *name).unwrap_or("");
    failure_lines(name, &format!("panicked: {}", panic_text(payload)))
}

/// The lines that end a check failed at step `name` for `reason`: every
/// line of the reason starts `check: <name>: `, the first also `FAILED: `,
/// and the verdict follows.
fn failure_lines(name: &str, reason: &str) -> Vec<String> {
    let mut lines = reason.lines();
    let mut out = vec![format!(
        "check: {name}: FAILED: {}",
        lines.next().unwrap_or("")
    )];
    out.extend(lines.map(|line| format!("check: {name}: {line}")));
    out.push(format!("check FAILED at {name}"));
    out
}

/// The text a panic was raised with, if it was text.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("without a message")
}

/// What `check` exits with when nothing failed but a step could not run
/// because QEMU is missing. 1 is a failure and 2 a usage error.
const CHECK_NOT_RUN_EXIT: u8 = 3;

/// Runs `steps` in order, sending a summary line through `report` as each
/// one finishes, and a last line saying how the check ended. Returns the
/// exit code.
///
/// Each step's line starts with `check: `, so the lines can be picked out of
/// the tools' own output. The last line is the verdict.
///
/// The first failing step ends the check; the steps after it do not run. A
/// step that panics has failed. A step that finds QEMU missing is a failure
/// if `require_qemu`; otherwise the rest still run, and unless one fails,
/// the last line says what did not run.
fn run_steps<'a>(
    steps: Vec<Runnable<'a>>,
    require_qemu: bool,
    current: &Mutex<&'static str>,
    report: &mut dyn FnMut(&str),
) -> u8 {
    let mut not_run = None;
    for (name, step) in steps {
        if let Ok(mut current) = current.lock() {
            *current = name;
        }
        // Caught here where panics unwind, as in the unit tests; the xtask
        // program aborts on a panic, and `check`'s panic hook reports it.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)).unwrap_or_else(
            |payload| Err(Stop::Failed(format!("panicked: {}", panic_text(&*payload)))),
        );
        let reason = match outcome {
            Ok(note) if note.is_empty() => {
                report(&format!("check: {name}: ok"));
                continue;
            }
            Ok(note) => {
                report(&format!("check: {name}: ok, {note}"));
                continue;
            }
            Err(Stop::QemuMissing(looked)) if !require_qemu => {
                report(&format!("check: {name}: NOT RUN: {looked}"));
                not_run.get_or_insert(name);
                continue;
            }
            Err(Stop::QemuMissing(looked)) => {
                format!("QEMU is not installed and BISMUTH_REQUIRE_QEMU is set: {looked}")
            }
            Err(Stop::Failed(reason)) => reason,
        };
        for line in failure_lines(name, &reason) {
            report(&line);
        }
        return 1;
    }
    match not_run {
        None => {
            report("check passed");
            0
        }
        Some(name) => {
            report(&format!("{name} NOT RUN: QEMU is not installed"));
            CHECK_NOT_RUN_EXIT
        }
    }
}

/// Turns a step's plain result into an [`Outcome`] with no note.
fn passed(result: Result<()>) -> Outcome {
    result.map(|()| String::new()).map_err(Stop::Failed)
}

/// A step that runs `cargo` with `args`.
fn cargo_step(name: &'static str, args: Vec<&'static str>) -> Step {
    (name, Action::Cargo(args))
}

/// Whether `BISMUTH_REQUIRE_QEMU`, read with `variable` (which gives an
/// environment variable's value, or `None` if it is unset), asks for a
/// missing QEMU to fail the check: any value but empty and `0` does,
/// `false` among them.
fn qemu_required(variable: impl FnOnce(&str) -> Option<String>) -> bool {
    variable("BISMUTH_REQUIRE_QEMU").is_some_and(|value| !value.is_empty() && value != "0")
}

#[cfg(test)]
thread_local! {
    // A subprocess can replace the work without bypassing check's environment,
    // panic hook, reporting or exit path. Other test threads keep the real steps.
    static CHECK_STEPS_OVERRIDE: std::cell::RefCell<Option<Vec<Runnable<'static>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs every check the pull request pipeline runs, printing a line per step
/// and a last line saying how it ended. Exits with [`CHECK_NOT_RUN_EXIT`] if
/// only the boot test could not run, for lack of QEMU; with
/// `BISMUTH_REQUIRE_QEMU` set (see [`qemu_required`]), that is an ordinary
/// failure. A panic in a step fails it, with the usual lines, and exits
/// with 1.
fn check() -> Result<()> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        for line in check_panic(&CURRENT_STEP, &CHILDREN, info.payload()) {
            println!("{line}");
        }
        std::process::exit(1);
    }));
    let require_qemu = qemu_required(|name| env::var(name).ok());
    let steps = check_steps()
        .into_iter()
        .map(|(name, action)| runnable(name, action, RULES))
        .collect();
    #[cfg(test)]
    let steps =
        CHECK_STEPS_OVERRIDE.with(|replacement| replacement.borrow_mut().take().unwrap_or(steps));
    match run_steps(steps, require_qemu, &CURRENT_STEP, &mut |line| {
        println!("{line}")
    }) {
        0 => Ok(()),
        code => std::process::exit(code.into()),
    }
}

/// The steps of `check`, in the order they run.
fn check_steps() -> Vec<Step> {
    let lints = |package, rest: &[&'static str]| {
        let mut args = vec!["clippy", "--package", package];
        args.extend(rest);
        args.extend(["--", "-D", "warnings"]);
        args
    };
    vec![
        ("map", Action::Own(Rule::Map)),
        cargo_step("format", vec!["fmt", "--all", "--check"]),
        cargo_step("unit tests (xtask)", vec!["test", "--package", "xtask"]),
        cargo_step("lints (xtask)", lints("xtask", &["--all-targets"])),
        cargo_step(
            "unit tests (acpi)",
            vec!["test", "--package", "bismuth-acpi"],
        ),
        cargo_step("lints (acpi)", lints("bismuth-acpi", &["--all-targets"])),
        cargo_step(
            "unit tests (apic)",
            vec!["test", "--package", "bismuth-apic"],
        ),
        cargo_step("lints (apic)", lints("bismuth-apic", &["--all-targets"])),
        cargo_step(
            "unit tests (descriptors)",
            vec!["test", "--package", "bismuth-descriptors"],
        ),
        cargo_step(
            "lints (descriptors)",
            lints("bismuth-descriptors", &["--all-targets"]),
        ),
        cargo_step(
            "unit tests (display)",
            vec!["test", "--package", "bismuth-display"],
        ),
        cargo_step(
            "lints (display)",
            lints("bismuth-display", &["--all-targets"]),
        ),
        cargo_step("unit tests (elf)", vec!["test", "--package", "bismuth-elf"]),
        cargo_step("lints (elf)", lints("bismuth-elf", &["--all-targets"])),
        cargo_step(
            "unit tests (fat32)",
            vec!["test", "--package", "bismuth-fat32"],
        ),
        cargo_step("lints (fat32)", lints("bismuth-fat32", &["--all-targets"])),
        cargo_step(
            "unit tests (frames)",
            vec!["test", "--package", "bismuth-frames"],
        ),
        cargo_step(
            "lints (frames)",
            lints("bismuth-frames", &["--all-targets"]),
        ),
        cargo_step("unit tests (gpt)", vec!["test", "--package", "bismuth-gpt"]),
        cargo_step("lints (gpt)", lints("bismuth-gpt", &["--all-targets"])),
        cargo_step(
            "unit tests (handoff)",
            vec!["test", "--package", "bismuth-handoff"],
        ),
        cargo_step(
            "lints (handoff)",
            lints("bismuth-handoff", &["--all-targets"]),
        ),
        cargo_step(
            "unit tests (nvme)",
            vec!["test", "--package", "bismuth-nvme"],
        ),
        cargo_step("lints (nvme)", lints("bismuth-nvme", &["--all-targets"])),
        cargo_step(
            "unit tests (paging)",
            vec!["test", "--package", "bismuth-paging"],
        ),
        cargo_step(
            "lints (paging)",
            lints("bismuth-paging", &["--all-targets"]),
        ),
        cargo_step("unit tests (pci)", vec!["test", "--package", "bismuth-pci"]),
        cargo_step("lints (pci)", lints("bismuth-pci", &["--all-targets"])),
        cargo_step(
            "unit tests (timers)",
            vec!["test", "--package", "bismuth-timers"],
        ),
        cargo_step(
            "lints (timers)",
            lints("bismuth-timers", &["--all-targets"]),
        ),
        cargo_step(
            "lints (kernel)",
            lints(KERNEL_PACKAGE, &["--target", KERNEL_TARGET]),
        ),
        cargo_step(
            "lints (kernel, qemu-exit)",
            lints(
                KERNEL_PACKAGE,
                &["--target", KERNEL_TARGET, "--features", "qemu-exit"],
            ),
        ),
        cargo_step(
            "lints (boot)",
            lints(BOOT_PACKAGE, &["--target", UEFI_TARGET]),
        ),
        cargo_step(
            "lints (boot, qemu-exit)",
            lints(
                BOOT_PACKAGE,
                &["--target", UEFI_TARGET, "--features", "qemu-exit"],
            ),
        ),
        ("footprint", Action::Own(Rule::Footprint)),
        ("kernel file", Action::Own(Rule::KernelFile)),
        (
            "reproducible kernel file",
            Action::Own(Rule::ReproducibleKernelFile),
        ),
        ("boot test", Action::Own(Rule::BootTest)),
    ]
}

/// A QEMU command set up to boot the folder `disk` through UEFI firmware, with
/// `memory` (its `-m` argument) on QEMU's q35 machine and no network card;
/// the caller adds the serial port, display and exit device it needs.
///
/// It runs from the repository root so the disk can be given as a relative
/// path, which avoids quoting problems with drive letters and spaces.
fn qemu_command(disk: &str, memory: &str) -> Result<Command> {
    let root = root();
    let qemu = find_qemu()?;
    let firmware = find_firmware()?;
    let mut command = Command::new(qemu);
    command
        .current_dir(&root)
        .args(["-machine", "q35", "-m", memory, "-nic", "none"])
        .arg("-drive")
        .arg(format!(
            "if=pflash,format=raw,readonly=on,file={}",
            firmware.code.display()
        ));
    if let Some(vars) = &firmware.vars {
        // The firmware writes its settings here, so give it a private copy.
        let copy = root.join("target").join("uefi-vars.fd");
        fs::copy(vars, &copy)
            .map_err(|error| format!("could not copy {}: {error}", vars.display()))?;
        command
            .arg("-drive")
            .arg("if=pflash,format=raw,file=target/uefi-vars.fd");
    }
    // QEMU presents the directory as a FAT-formatted disk.
    command
        .arg("-drive")
        .arg(format!("format=raw,file=fat:rw:{disk}"));
    Ok(command)
}

/// The name QEMU's program is started by from `PATH`.
const QEMU_NAME: &str = "qemu-system-x86_64";

/// Decides which QEMU program to run: `variable` (the value of
/// `BISMUTH_QEMU`) as given, if set; otherwise [`QEMU_NAME`] if `on_path`
/// says it starts from `PATH`; otherwise the first of the `usual` install
/// paths that exists, as marked. If none, QEMU is not installed, and the
/// error says where it looked.
fn locate_qemu(
    variable: Option<std::ffi::OsString>,
    on_path: impl FnOnce() -> bool,
    usual: &[(&Path, bool)],
) -> Result<PathBuf> {
    if let Some(path) = variable {
        return Ok(path.into());
    }
    if on_path() {
        return Ok(QEMU_NAME.into());
    }
    if let Some((path, _)) = usual.iter().find(|(_, exists)| *exists) {
        return Ok(path.to_path_buf());
    }
    let paths: Vec<String> = usual.iter().map(|(p, _)| p.display().to_string()).collect();
    Err(format!(
        "BISMUTH_QEMU is not set, {QEMU_NAME} is not on PATH, and {} does not exist",
        paths.join(" or ")
    ))
}

/// Looks for QEMU as [`locate_qemu`] says, on this machine.
fn look_for_qemu() -> Result<PathBuf> {
    let on_path = || {
        Command::new(QEMU_NAME)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    };
    let windows_default = Path::new(r"C:\Program Files\qemu\qemu-system-x86_64.exe");
    let usual = [(windows_default, windows_default.is_file())];
    locate_qemu(env::var_os("BISMUTH_QEMU"), on_path, &usual)
}

/// Finds the QEMU program: `BISMUTH_QEMU`, then `PATH`, then the default
/// Windows install folder.
fn find_qemu() -> Result<PathBuf> {
    look_for_qemu().map_err(|looked| {
        format!(
            "could not find {QEMU_NAME} ({looked}). Install QEMU, or set BISMUTH_QEMU to its path"
        )
    })
}

/// UEFI firmware files for QEMU.
struct Firmware {
    /// The firmware program itself, mapped read-only.
    code: PathBuf,
    /// The firmware's settings store, if the firmware build uses a separate one.
    vars: Option<PathBuf>,
}

/// Finds UEFI firmware: `BISMUTH_OVMF_CODE` (and optionally
/// `BISMUTH_OVMF_VARS`), then the places common QEMU packages install it.
fn find_firmware() -> Result<Firmware> {
    if let Some(code) = env::var_os("BISMUTH_OVMF_CODE") {
        return Ok(Firmware {
            code: code.into(),
            vars: env::var_os("BISMUTH_OVMF_VARS").map(PathBuf::from),
        });
    }
    const KNOWN: &[(&str, &str)] = &[
        // Debian and Ubuntu, `ovmf` package.
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
        // Arch, `edk2-ovmf` package.
        (
            "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
        ),
        // Fedora, `edk2-ovmf` package.
        (
            "/usr/share/edk2/ovmf/OVMF_CODE.fd",
            "/usr/share/edk2/ovmf/OVMF_VARS.fd",
        ),
        // Firmware bundled with QEMU itself.
        (
            "/usr/share/qemu/edk2-x86_64-code.fd",
            "/usr/share/qemu/edk2-i386-vars.fd",
        ),
        (
            "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
            "/opt/homebrew/share/qemu/edk2-i386-vars.fd",
        ),
        (
            "/usr/local/share/qemu/edk2-x86_64-code.fd",
            "/usr/local/share/qemu/edk2-i386-vars.fd",
        ),
        (
            r"C:\Program Files\qemu\share\edk2-x86_64-code.fd",
            r"C:\Program Files\qemu\share\edk2-i386-vars.fd",
        ),
    ];
    for (code, vars) in KNOWN {
        if Path::new(code).is_file() {
            let vars = Path::new(vars);
            return Ok(Firmware {
                code: code.into(),
                vars: vars.is_file().then(|| vars.to_path_buf()),
            });
        }
    }
    Err(
        "could not find UEFI firmware for QEMU. Install it (the `ovmf` package on \
         Debian and Ubuntu; it ships with QEMU on Windows and macOS), or set \
         BISMUTH_OVMF_CODE to the firmware file"
            .into(),
    )
}

/// The feature map: what exists, where it lives and how to exercise it.
const MAP_FILE: &str = "docs/map.md";

#[cfg(test)]
type MapInputs = (PathBuf, Result<Vec<String>>);

#[cfg(test)]
thread_local! {
    // Consume both inputs together, even if reading the map fails.
    static MAP_INPUTS: std::cell::Cell<Option<MapInputs>> = const { std::cell::Cell::new(None) };
}

/// Fails if the feature map names a file or folder that does not exist, or
/// does not name a file that [`map_rows`] says needs a row, and otherwise
/// returns how many paths it names.
///
/// A map that points at things that have moved misleads whoever reads it, so
/// this keeps it from going stale without anyone noticing.
fn check_map() -> Result<usize> {
    #[cfg(not(test))]
    let root = root();
    #[cfg(test)]
    let (root, listing) = MAP_INPUTS
        .take()
        .map_or_else(|| (root(), None), |(root, files)| (root, Some(files)));
    let text = fs::read_to_string(root.join(MAP_FILE))
        .map_err(|error| format!("could not read {MAP_FILE}: {error}"))?;
    let list = || map_rows::repository_files(&root);
    #[cfg(test)]
    let list = || listing.unwrap_or_else(list);
    let files = list()?;
    map_problems(&text, |path| root.join(path).exists(), &files)
}

/// [`check_map`] on the map `text`, where `exists` says whether a path
/// exists and `files` are the repository's files. Any code span naming a
/// path that does not exist fails; only one in a table row counts as a row
/// for a file.
fn map_problems(text: &str, exists: impl Fn(&str) -> bool, files: &[String]) -> Result<usize> {
    let paths = paths_in_markdown(text);
    let mut missing = Vec::new();
    for path in &paths {
        if !exists(path) && !missing.contains(path) {
            missing.push(*path);
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "{MAP_FILE} names paths that do not exist: {}",
            missing.join(", ")
        ));
    }
    let unnamed = map_rows::unnamed(files, &paths_in_table_rows(text));
    if unnamed.is_empty() {
        Ok(paths.len())
    } else {
        Err(format!(
            "{MAP_FILE} does not name {}; add a row for each, or name it in the row of the part \
             it belongs to",
            unnamed.join(", ")
        ))
    }
}

/// Returns the repository paths a Markdown document names in `code spans`.
///
/// A code span counts as a path when it has no spaces and contains a `/`.
/// Commands such as `cargo xtask test` and plain names such as `efi_main` are
/// therefore ignored. Fenced code blocks are skipped.
fn paths_in_markdown(text: &str) -> Vec<&str> {
    code_span_paths(text, |_| true)
}

/// The paths [`paths_in_markdown`] finds in the table rows of `text`: the
/// lines that start with `|`.
fn paths_in_table_rows(text: &str) -> Vec<&str> {
    code_span_paths(text, |line| line.trim_start().starts_with('|'))
}

/// The paths [`paths_in_markdown`] finds in the lines of `text` that `keep`
/// accepts.
fn code_span_paths(text: &str, keep: impl Fn(&str) -> bool) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut fence = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some((marker, length)) = fence {
            let end = trimmed.bytes().take_while(|&byte| byte == marker).count();
            if end >= length && trimmed[end..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ (b'`' | b'~')) = trimmed.bytes().next() {
            let length = trimmed.bytes().take_while(|&byte| byte == marker).count();
            if length >= 3 {
                fence = Some((marker, length));
                continue;
            }
        }
        if !keep(line) {
            continue;
        }
        // CommonMark 0.31.2 section 6.1: delimiters are maximal backtick
        // runs of equal length. Only this same-line matching rule is used;
        // content stays raw, with no Markdown normalization or escaping.
        let mut runs = Vec::new();
        let mut bytes = line.bytes().enumerate().peekable();
        while let Some((start, byte)) = bytes.next() {
            if byte == b'`' {
                let mut length = 1;
                while bytes.peek().is_some_and(|&(_, byte)| byte == b'`') {
                    bytes.next();
                    length += 1;
                }
                runs.push((start, length));
            }
        }
        // Index the next equal run once, so unmatched openers do not
        // repeatedly scan the rest of the line. All slice boundaries are
        // at ASCII backticks, hence also at UTF-8 character boundaries.
        let mut next = vec![None; runs.len()];
        let mut last = std::collections::HashMap::new();
        for (index, &(_, length)) in runs.iter().enumerate().rev() {
            next[index] = last.insert(length, index);
        }
        let mut index = 0;
        while index < runs.len() {
            if let Some(close) = next[index] {
                let (start, length) = runs[index];
                let span = &line[start + length..runs[close].0];
                if span.contains('/') && !span.contains(char::is_whitespace) {
                    paths.push(span.trim_end_matches('/'));
                }
                index = close + 1;
            } else {
                index += 1;
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::{
        CLOCK_CHECK_NS, Reference, TIMER_ASKED_HZ, TIMER_ELAPSED_MOST_US, TIMER_LEAST_PERCENT,
        TIMER_TICKS, no_clock_scenario, no_hpet_scenario, timer_lines, timer_masked_scenario,
    };
    use super::{DEFAULT_FUNCTIONS, NO_NVME, pci_scenarios};
    use super::{
        DELIBERATE_FAULTS, FAULT_MARKER, FaultLine, KERNEL_MARKER, KERNEL_SUCCESS_EXIT, LARGE,
        NO_SCREEN, QEMU_SUCCESS_EXIT, Result, Runnable, Scenario, Stop, acpi_error_scenarios,
        boot_failure, copied_line, damaged_handoff_scenario, damaged_map_scenario, describe_kernel,
        fault_scenario, get_u64, locate_qemu, map_problems, moved_map_scenario,
        no_display_scenario, no_room_scenario, page_images, panic_scenario, paths_in_markdown,
        placed_line, processors_scenario, ramfb_scenario, remap_config, run_steps, scenarios,
        screen_fault_scenario, screen_scenario, screen_scroll_scenario, set_u64, split_kernel,
        started_on, with_acpi, with_frames,
    };
    use bismuth_elf::place::{
        Error as PlaceError, KERNEL_BASE, PAGE_LIMIT, STACK_BOTTOM, STACK_GUARD, STACK_TOP,
    };
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn footprint_rule_checks_the_report_and_propagates_input_errors() {
        use super::{SNAPSHOT_INPUTS, check_snapshot};
        use std::fs;

        struct Stored(PathBuf);
        impl Drop for Stored {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!(
            "bismuth-footprint-rule-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::File::create_new(&path).unwrap();
        let stored = Stored(path);
        fs::write(&stored.0, "kernel file bytes: 100\r\n").unwrap();

        let check = |report| {
            SNAPSHOT_INPUTS.set(Some((report, stored.0.clone())));
            check_snapshot()
        };
        assert_eq!(check(Ok("kernel file bytes: 100\n".into())), Ok(()));
        let changed = check(Ok("kernel file bytes: 101\n".into())).unwrap_err();
        assert!(
            changed.starts_with(
                "the footprint differs from snapshots/footprint.txt (- stored, + now):\n\
                 - kernel file bytes: 100\n+ kernel file bytes: 101\n"
            ),
            "{changed}"
        );
        fs::remove_file(&stored.0).unwrap();
        let missing = check(Ok("kernel file bytes: 100\n".into())).unwrap_err();
        assert!(
            missing.starts_with("could not read snapshots/footprint.txt:"),
            "{missing}"
        );
        assert!(
            missing.ends_with("Run `cargo xtask snapshot --update` to create it"),
            "{missing}"
        );
        assert_eq!(
            check(Err("measurement failed".into())),
            Err("measurement failed".into())
        );
    }

    fn missing() -> Scenario {
        Scenario::error("missing", None, "file not found")
    }

    #[test]
    fn kernel_success_needs_its_own_newline() {
        let scenario = Scenario::new("success", None, KERNEL_MARKER.into(), KERNEL_SUCCESS_EXIT);
        let verdict = |serial: &str| boot_failure(&scenario, Some(KERNEL_SUCCESS_EXIT), serial);
        for tail in ["\n", "\r\n", "\npartial noise"] {
            let serial = format!("BISMUTH BOOT OK\n{KERNEL_MARKER}{tail}");
            assert_eq!(verdict(&serial), None, "{serial:?}");
        }
        for tail in ["", "\r"] {
            let serial = format!("BISMUTH BOOT OK\n{KERNEL_MARKER}{tail}");
            assert!(verdict(&serial).is_some(), "{serial:?}");
        }
        let stale = format!("{KERNEL_MARKER}\nBISMUTH BOOT OK\n{KERNEL_MARKER}");
        assert!(verdict(&stale).is_some());
        assert!(
            boot_failure(&scenario, None, &stale)
                .unwrap()
                .contains("did not exit")
        );
        assert!(
            boot_failure(&scenario, Some(35), &stale)
                .unwrap()
                .contains("code 35")
        );
        let other = "BISMUTH BOOT OK\nBISMUTH KERNEL FILE ERROR: file not found";
        assert_eq!(boot_failure(&missing(), Some(35), other), None);
    }

    #[test]
    fn a_boot_with_the_lines_in_order_and_the_right_code_passes() {
        let serial = "firmware noise\r\nBISMUTH BOOT OK\r\nconsole\r\n\
                      BISMUTH KERNEL FILE ERROR: file not found\r\n";
        assert_eq!(boot_failure(&missing(), Some(35), serial), None);
    }

    #[test]
    fn a_boot_fails_on_a_hang_a_wrong_code_or_a_missing_line() {
        let serial = "BISMUTH BOOT OK\nBISMUTH KERNEL FILE ERROR: file not found\n";
        let failure = |status, serial| boot_failure(&missing(), status, serial).expect("fails");
        assert!(failure(None, serial).contains("did not exit"));
        let fault = "BISMUTH BOOT OK\r\n!!!! X64 Exception Type - 0E(#PF - Page-Fault)  CPU \
                     Apic ID - 00000000 !!!!\r\nRIP  - FFFFFFFF80000000\r\n";
        assert_eq!(
            failure(None, fault),
            "the firmware reported a processor exception and QEMU was stopped: \
             !!!! X64 Exception Type - 0E(#PF - Page-Fault)  CPU Apic ID - 00000000 !!!!"
        );
        assert!(failure(Some(33), serial).contains("code 33, expected 35"));
        assert!(failure(Some(35), "BISMUTH BOOT OK\n").contains("did not contain"));
        // Out of order, or only part of a line.
        let reversed = "BISMUTH KERNEL FILE ERROR: file not found\nBISMUTH BOOT OK\n";
        assert!(failure(Some(35), reversed).contains("in order"));
        let partial = "BISMUTH BOOT OK\nBISMUTH KERNEL FILE ERROR: file not found here\n";
        assert!(failure(Some(35), partial).contains("did not contain"));
    }

    #[test]
    fn a_boot_fails_on_a_line_that_must_be_absent() {
        let mut scenario = missing();
        scenario.absent.push("NOT THIS".to_string());
        let good = "BISMUTH BOOT OK\nBISMUTH KERNEL FILE ERROR: file not found\n";
        assert_eq!(boot_failure(&scenario, Some(35), good), None);
        let bad = "NOT THIS\nBISMUTH BOOT OK\nBISMUTH KERNEL FILE ERROR: file not found\n";
        let failure = boot_failure(&scenario, Some(35), bad).expect("fails");
        assert!(failure.contains("contained \"NOT THIS\""), "{failure}");
    }

    #[test]
    fn an_expected_line_ending_in_a_question_mark_matches_only_0_or_1() {
        let scenario = Scenario::new("bit", None, "LINE a=1 b=?".to_string(), 33);
        for (serial, passes) in [
            ("BISMUTH BOOT OK\nLINE a=1 b=0\n", true),
            ("BISMUTH BOOT OK\nLINE a=1 b=1\r\n", true),
            ("BISMUTH BOOT OK\nLINE a=1 b=\n", false),
            ("BISMUTH BOOT OK\nLINE a=1 b=2\n", false),
            ("BISMUTH BOOT OK\nLINE a=1 b=10\n", false),
            ("BISMUTH BOOT OK\nLINE a=1 b=1 more\n", false),
            ("BISMUTH BOOT OK\nLINE a=1 b=?\n", false),
            ("BISMUTH BOOT OK\nLINE a=2 b=0\n", false),
            ("BISMUTH BOOT OK\nLINE a=1\n", false),
        ] {
            assert_eq!(
                boot_failure(&scenario, Some(33), serial).is_none(),
                passes,
                "{serial}"
            );
        }
    }

    #[test]
    fn trailing_bit_checks_preceding_fields_and_their_captures() {
        let mut scenario = Scenario::new("bit", None, "LINE a=[hex] n=[n:1..=2] bit=?".into(), 33);
        scenario.lines.push("NEXT n=[=n]".into());
        for (line, next, passes) in [
            ("LINE a=0xa n=1 bit=0", 1, true),
            ("LINE a=0x10 n=2 bit=1", 2, true),
            ("LINE a=0xa n=2 bit=0", 1, false),
            ("LINE a=0xa n=3 bit=1", 3, false),
            ("LINE a=0xA n=1 bit=0", 1, false),
            ("other LINE a=0xa n=1 bit=0", 1, false),
            ("LINE a=0xa n=1 bit=10", 1, false),
            ("LINE a=0xa n=1 bit=1 more", 1, false),
        ] {
            let serial = format!("BISMUTH BOOT OK\n{line}\nNEXT n={next}\n");
            assert_eq!(
                boot_failure(&scenario, Some(33), &serial).is_none(),
                passes,
                "{serial}"
            );
        }
    }

    #[test]
    fn trailing_bit_rejects_printed_placeholders() {
        let scenario = Scenario::new("bit", None, "LINE a=[hex] n=[n:1..=2] bit=?".into(), 33);
        let serial = "BISMUTH BOOT OK\nLINE a=[hex] n=[n:1..=2] bit=0\n";
        assert!(boot_failure(&scenario, Some(33), serial).is_some());
    }

    #[test]
    fn trailing_bit_failure_discards_captures_from_that_line() {
        let mut scenario = Scenario::new("bit", None, "LINE n=[n:1..=2] bit=?".into(), 33);
        scenario.lines.push("NEXT n=[=n]".into());
        for (next, passes) in [(1, false), (2, true)] {
            let serial =
                format!("BISMUTH BOOT OK\nLINE n=1 bit=2\nLINE n=2 bit=1\nNEXT n={next}\n");
            assert_eq!(
                boot_failure(&scenario, Some(33), &serial).is_none(),
                passes,
                "{serial}"
            );
        }
    }

    #[test]
    fn a_range_in_an_expected_line_matches_only_a_number_inside_it() {
        let expected = "LEFT n=[1..=512] pages=[40000..=60000]";
        for (printed, passes) in [
            ("LEFT n=1 pages=40000", true),
            ("LEFT n=512 pages=60000", true),
            ("LEFT n=97 pages=52313", true),
            ("LEFT n=0 pages=52313", false),
            ("LEFT n=513 pages=52313", false),
            ("LEFT n=97 pages=39999", false),
            ("LEFT n=97 pages=60001", false),
            ("LEFT n=97 pages=", false),
            ("LEFT n= pages=52313", false),
            ("LEFT n=97 pages=52313 more", false),
            ("LEFT n=97 pages=52313x", false),
            ("LEFT m=97 pages=52313", false),
            ("LEFT n=97 pages=99999999999999999999999", false),
            ("LEFT n=[1..=512] pages=[40000..=60000]", false),
        ] {
            assert_eq!(super::line_matches(expected, printed), passes, "{printed}");
        }
        // A line without a range must be the same.
        assert!(super::line_matches("plain", "plain"));
        assert!(!super::line_matches("plain", "plainer"));
    }

    #[test]
    fn shared_page_refuses_two_segments_with_an_empty_load_between_them() {
        let mut kernel = three_segment_kernel();
        // Enter the first segment. The middle PT_LOAD takes no memory.
        set_u64(&mut kernel, 24, KERNEL_BASE + 0x40);
        set_u64(&mut kernel, 64, 0x5_0000_0001);
        set_u64(&mut kernel, 152, 0);
        set_u64(&mut kernel, 160, 0);
        assert_shared_page_refusal(&kernel, 0, 2);
    }

    #[test]
    fn shared_page_refuses_a_pair_with_stricter_than_page_alignment() {
        let mut kernel = three_segment_kernel();
        // The first starts on an odd 4 KiB page. The second, entered at
        // byte 0x40, starts at file offset zero and is 8 KiB aligned.
        set_u64(&mut kernel, 80, KERNEL_BASE + 0x1000);
        set_u64(&mut kernel, 128, 0);
        set_u64(&mut kernel, 136, KERNEL_BASE + 0x2000);
        set_u64(&mut kernel, 24, KERNEL_BASE + 0x2040);
        set_u64(&mut kernel, 168, 0x2000);
        set_u64(&mut kernel, 192, KERNEL_BASE + 0x4000);
        assert_shared_page_refusal(&kernel, 0, 1);
    }

    #[test]
    fn shared_page_uses_an_empty_slot_when_only_one_segment_takes_pages() {
        let mut kernel = two_segment_kernel();
        // Only the second segment has memory and contains the entry.
        set_u64(&mut kernel, 96, 0);
        set_u64(&mut kernel, 104, 0);
        assert_shared_page_refusal(&kernel, 0, 1);

        let mut kernel = two_segment_kernel();
        // Only the first segment has memory and contains the entry.
        set_u64(&mut kernel, 24, KERNEL_BASE + 0x40);
        set_u64(&mut kernel, 64, 0x5_0000_0001);
        set_u64(&mut kernel, 152, 0);
        set_u64(&mut kernel, 160, 0);
        assert_shared_page_refusal(&kernel, 0, 1);
    }

    fn assert_shared_page_refusal(kernel: &[u8], first: usize, second: usize) {
        let original = bismuth_elf::Elf::parse(kernel).expect("valid input ELF");
        bismuth_elf::place::place(&original).expect("placeable input");
        let case = scenarios(kernel)
            .expect("scenarios")
            .into_iter()
            .find(|case| case.name == "shared-page")
            .expect("shared-page scenario");
        let image = case.kernel.as_deref().expect("kernel file");
        let elf = bismuth_elf::Elf::parse(image).expect("generated ELF parses");
        assert_eq!(
            bismuth_elf::place::place(&elf).unwrap_err(),
            PlaceError::SharedPage { first, second }
        );
        assert_eq!(
            case.lines.last().expect("placement error"),
            &format!("BISMUTH KERNEL PLACE ERROR: segments {first} and {second} share a page")
        );
        assert_eq!(case.exit_code, 35);
    }

    #[test]
    fn the_scenarios_damage_the_kernel_as_named() {
        let kernel = two_segment_kernel();
        let all = scenarios(&kernel).expect("scenarios");
        let names: Vec<_> = all.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "normal",
                "missing",
                "empty",
                "bad-signature",
                "truncated",
                "linked-low",
                "shared-page",
                "too-large",
                "long-segment",
                "entry-not-code",
                "top-page",
                "no-execute"
            ]
        );
        assert_eq!(
            all[0].lines[1],
            "BISMUTH KERNEL FILE OK entry=0xffffffff80001040 segments=2 bytes=8192"
        );
        assert_eq!(all[0].exit_code, KERNEL_SUCCESS_EXIT);
        assert_eq!(all[1].kernel, None);
        assert_eq!(all[2].kernel.as_deref(), Some(&[][..]));
        for (scenario, error) in [
            (&all[3], bismuth_elf::Error::BadSignature),
            (&all[4], bismuth_elf::Error::ProgramHeadersOutsideFile),
        ] {
            let file = scenario.kernel.as_deref().expect("has a file");
            assert_eq!(bismuth_elf::Elf::parse(file).map(|_| ()), Err(error));
            assert_eq!(scenario.exit_code, 35);
        }
        // The read-only page, plus the code grown to the limit on its own.
        let pages = 1 + PAGE_LIMIT;
        for (scenario, error, line) in [
            (
                &all[5],
                PlaceError::EntryBelowBase,
                "entry point below 0xffffffff80000000".to_string(),
            ),
            (
                &all[6],
                PlaceError::SharedPage {
                    first: 0,
                    second: 1,
                },
                "segments 0 and 1 share a page".to_string(),
            ),
            (
                &all[7],
                PlaceError::TooManyPages { pages },
                format!("{pages} pages, more than the limit of {PAGE_LIMIT}"),
            ),
            (
                &all[9],
                PlaceError::EntryNotExecutable,
                "entry point not in an executable segment".to_string(),
            ),
        ] {
            let file = scenario.kernel.as_deref().expect("has a file");
            let elf = bismuth_elf::Elf::parse(file).expect("the ELF reader accepts it");
            assert_eq!(bismuth_elf::place::place(&elf).map(|_| ()), Err(error));
            assert_eq!(
                scenario.lines[1],
                format!("BISMUTH KERNEL PLACE ERROR: {line}")
            );
            assert_eq!(scenario.exit_code, 35);
        }
    }

    /// A 4 KiB x86-64 ELF executable whose one program header is a loadable
    /// segment with `flags`, holding the whole file at [`KERNEL_BASE`], and
    /// whose entry is `entry`. Layouts from the gABI "ELF Header" and
    /// "Program Header" sections.
    pub(crate) fn kernel_file(flags: u32, entry: u64, headers: u16) -> Vec<u8> {
        let mut file = vec![0u8; 4096];
        let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, &[0x7F, b'E', b'L', b'F', 2, 1, 1]);
        put(16, &2u16.to_le_bytes()); // ET_EXEC
        put(18, &62u16.to_le_bytes()); // EM_X86_64
        put(20, &1u32.to_le_bytes());
        put(24, &entry.to_le_bytes());
        put(32, &64u64.to_le_bytes());
        put(52, &64u16.to_le_bytes());
        put(54, &56u16.to_le_bytes());
        put(56, &headers.to_le_bytes());
        put(64, &1u32.to_le_bytes()); // PT_LOAD
        put(68, &flags.to_le_bytes());
        put(80, &KERNEL_BASE.to_le_bytes());
        put(96, &4096u64.to_le_bytes());
        put(104, &4096u64.to_le_bytes());
        put(112, &4096u64.to_le_bytes());
        file
    }

    #[test]
    fn a_kernel_entered_in_an_executable_segment_passes() {
        let text = describe_kernel(&kernel_file(0b101, KERNEL_BASE + 0x40, 1)).expect("passes");
        assert_eq!(
            text,
            "Executable, entry 0xffffffff80000040, 4096 bytes\n  load 0xffffffff80000000: \
             0x1000 bytes from offset 0x0, 0x1000 in memory, align 0x1000, r-x\n"
        );
    }

    #[test]
    fn a_kernel_entered_in_a_data_segment_fails() {
        let error = describe_kernel(&kernel_file(0b110, KERNEL_BASE + 0x40, 1)).expect_err("fails");
        assert!(
            error.starts_with("the kernel cannot be placed as linked: EntryNotExecutable\n"),
            "{error}"
        );
    }

    #[test]
    fn a_kernel_entered_outside_every_segment_fails() {
        let error =
            describe_kernel(&kernel_file(0b101, KERNEL_BASE + 0x1000, 1)).expect_err("fails");
        assert!(
            error.starts_with("the kernel cannot be placed as linked: EntryNotExecutable\n"),
            "{error}"
        );
    }

    #[test]
    fn a_kernel_without_loadable_segments_fails() {
        let error = describe_kernel(&kernel_file(0b101, KERNEL_BASE + 0x40, 0)).expect_err("fails");
        assert!(error.contains("no loadable segment"), "{error}");
    }

    #[test]
    fn a_file_the_reader_rejects_fails() {
        let error = describe_kernel(&[0x7F, b'E', b'L', b'F']).expect_err("fails");
        assert_eq!(error, "the ELF reader rejected the kernel: Truncated");
    }

    #[test]
    fn a_kernel_linked_low_fails_the_file_check() {
        // gABI ch. 5, "Program Header": `p_vaddr` is the eight bytes at 16.
        let mut file = kernel_file(0b101, 0x20_0040, 1);
        file[80..88].copy_from_slice(&0x20_0000u64.to_le_bytes());
        let error = describe_kernel(&file).expect_err("fails");
        assert!(
            error.starts_with("the kernel cannot be placed as linked: EntryBelowBase\n"),
            "{error}"
        );
        // Entered high but placed low.
        file[24..32].copy_from_slice(&(KERNEL_BASE + 0x40).to_le_bytes());
        let error = describe_kernel(&file).expect_err("fails");
        assert!(
            error.starts_with("the kernel cannot be placed as linked: BelowBase { segment: 0 }"),
            "{error}"
        );
    }

    /// An 8 KiB kernel file with two loadable segments of one page each, a
    /// read-only one at [`KERNEL_BASE`] and the code after it, holding the
    /// whole file. Layouts from the gABI "Program Header" section.
    fn two_segment_kernel() -> Vec<u8> {
        let mut file = kernel_file(0b100, KERNEL_BASE + 0x1040, 2);
        file.resize(0x2000, 0);
        let mut put =
            |at: usize, value: u64| file[at..at + 8].copy_from_slice(&value.to_le_bytes());
        put(120, 0x5_0000_0001); // PT_LOAD, then flags r-x
        put(128, 0x1000);
        put(136, KERNEL_BASE + 0x1000);
        put(152, 0x1000);
        put(160, 0x1000);
        put(168, 0x1000);
        // Something to sum besides the headers.
        for (i, byte) in file[0x1000..].iter_mut().enumerate() {
            *byte = i as u8;
        }
        file
    }

    /// [`two_segment_kernel`] as the linker leaves it: a third program
    /// header that loads nothing (`PT_NOTE`) with its contents after the
    /// segments, then a section standing for debug information, the
    /// section names and the section header table, which the file header
    /// points to. Layouts from the gABI "ELF Header", "Program Header" and
    /// "Sections" sections.
    fn linked_kernel_file() -> Vec<u8> {
        let mut file = two_segment_kernel();
        file[56..58].copy_from_slice(&3u16.to_le_bytes());
        set_u64(&mut file, 176, 4); // PT_NOTE, no flags
        set_u64(&mut file, 184, 0x2000);
        set_u64(&mut file, 208, 0x10);
        file.extend([0x4E; 0x10]); // The note, to 0x2010.
        file.extend([0xDB; 0x31]); // Debug information, to 0x2041.
        file.extend(LINKED_NAMES); // Section names, to 0x205E.
        let table = file.len().next_multiple_of(8);
        file.resize(table, 0);
        let section = |name: u32, kind: u32, offset: u64, size: u64| {
            let mut header = [0u8; 64];
            header[0..4].copy_from_slice(&name.to_le_bytes());
            header[4..8].copy_from_slice(&kind.to_le_bytes());
            header[24..32].copy_from_slice(&offset.to_le_bytes());
            header[32..40].copy_from_slice(&size.to_le_bytes());
            header[48..56].copy_from_slice(&1u64.to_le_bytes());
            header
        };
        let names = LINKED_NAMES.len() as u64;
        for header in [
            section(0, 0, 0, 0),
            section(1, 1, 0x1000, 0x1000), // .text, loaded
            section(7, 1, 0x2010, 0x31),   // .debug_info
            section(19, 3, 0x2041, names), // .shstrtab
            section(29, 8, 0x2010, 0x100), // .bss
        ] {
            file.extend(header);
        }
        set_u64(&mut file, 40, table as u64);
        file[58..60].copy_from_slice(&64u16.to_le_bytes());
        file[60..62].copy_from_slice(&5u16.to_le_bytes());
        file[62..64].copy_from_slice(&3u16.to_le_bytes());
        file
    }

    /// The section names of [`linked_kernel_file`].
    const LINKED_NAMES: &[u8] = b"\0.text\0.debug_info\0.shstrtab\0.bss\0";

    /// The `sh_type` and `sh_offset` of section `index` in `file`.
    fn section_at(file: &[u8], index: usize) -> (u32, u64) {
        let header = get_u64(file, 40) as usize + 64 * index;
        let kind = u32::from_le_bytes(file[header + 4..header + 8].try_into().expect("four"));
        (kind, get_u64(file, header + 24))
    }

    #[test]
    fn kernel_rule_compares_both_files_and_reports_a_missing_full_file() {
        use super::{KERNEL_CHECK_PATHS, check_kernel};
        use std::fs;

        struct Files(PathBuf);
        impl Drop for Files {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("lean"));
                let _ = fs::remove_file(self.0.join("full"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "bismuth-kernel-rule-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let files = Files(dir);
        let lean_path = files.0.join("lean");
        let full_path = files.0.join("full");
        let check = || {
            KERNEL_CHECK_PATHS.set(Some((lean_path.clone(), full_path.clone())));
            check_kernel()
        };

        let (mut full, lean) = split_kernel(&linked_kernel_file()).unwrap();
        assert_ne!(full.len(), lean.len());
        fs::write(&lean_path, &lean).unwrap();
        fs::write(&full_path, &full).unwrap();
        assert_eq!(check(), Ok(()));

        // Change one byte of the loaded .text section, leaving both ELF
        // layouts intact. A parse or placement error would prove nothing.
        full[0x1000] ^= 1;
        describe_kernel(&full).expect("the changed full file is still valid");
        let images = |bytes: &[u8]| page_images(bytes, &bismuth_elf::Elf::parse(bytes).unwrap());
        assert_ne!(images(&full), images(&lean));
        fs::write(&full_path, &full).unwrap();
        assert_eq!(
            check(),
            Err("the lean kernel file loads other pages than the full one".into())
        );

        fs::remove_file(&full_path).unwrap();
        let error = check().unwrap_err();
        assert!(
            error.starts_with(&format!("could not read {}: ", full_path.display())),
            "{error}"
        );
    }

    #[test]
    fn the_full_and_lean_kernel_files_load_the_same_pages() {
        let linked = linked_kernel_file();
        let (full, lean) = split_kernel(&linked).expect("splits");
        let full_elf = bismuth_elf::Elf::parse(&full).expect("full reads");
        let lean_elf = bismuth_elf::Elf::parse(&lean).expect("lean reads");
        assert_eq!(page_images(&full, &full_elf), page_images(&lean, &lean_elf));
        assert_eq!(copied_line(&full, &full_elf), copied_line(&lean, &lean_elf));
        assert_eq!(placed_line(&full, &full_elf), placed_line(&lean, &lean_elf));
        // The table follows the loaded contents, which end with the note.
        assert_eq!(get_u64(&full, 40), 0x2010);
        assert_eq!(full[..0x2010], lean[..0x2010]);
        // Only the table's offset in the file header differs from the
        // linker's file.
        let mut header = linked[..0x2010].to_vec();
        set_u64(&mut header, 40, 0x2010);
        assert_eq!(full[..0x2010], header[..]);
    }

    #[test]
    fn the_full_kernel_file_keeps_every_section_after_the_table() {
        let (full, _) = split_kernel(&linked_kernel_file()).expect("splits");
        // The table, five headers, then the names, then the debug section.
        assert_eq!(full.len(), 0x2010 + 5 * 64 + LINKED_NAMES.len() + 0x31);
        assert_eq!(section_at(&full, 1), (1, 0x1000));
        assert_eq!(section_at(&full, 3), (3, 0x2150));
        assert_eq!(full[0x2150..0x2150 + LINKED_NAMES.len()], *LINKED_NAMES);
        let debug = 0x2150 + LINKED_NAMES.len();
        assert_eq!(section_at(&full, 2), (1, debug as u64));
        assert!(full[debug..].iter().all(|&byte| byte == 0xDB));
        assert_eq!(section_at(&full, 4), (8, 0x2010));
    }

    #[test]
    fn the_lean_kernel_file_keeps_only_the_section_names() {
        let (full, lean) = split_kernel(&linked_kernel_file()).expect("splits");
        assert_eq!(lean.len(), 0x2150 + LINKED_NAMES.len());
        assert_eq!(lean[0x2150..], *LINKED_NAMES);
        // The debug section takes no space in the file.
        assert_eq!(section_at(&lean, 2), (8, section_at(&full, 2).1));
        assert_eq!(section_at(&lean, 3), section_at(&full, 3));
        assert!(
            !lean
                .windows(0x31)
                .any(|run| run.iter().all(|&byte| byte == 0xDB))
        );
    }

    #[test]
    fn a_lean_kernel_with_loaded_section_names_ends_at_the_section_headers() {
        let mut linked = linked_kernel_file();
        // The first segment has room for the names after the program headers.
        let names = 0x300;
        linked[names..names + LINKED_NAMES.len()].copy_from_slice(LINKED_NAMES);
        let names_header = get_u64(&linked, 40) as usize + 3 * 64;
        set_u64(&mut linked, names_header + 24, names as u64);

        let (full, lean) = split_kernel(&linked).expect("splits");
        let full_elf = bismuth_elf::Elf::parse(&full).expect("full reads");
        let lean_elf = bismuth_elf::Elf::parse(&lean).expect("lean reads");
        assert_eq!(page_images(&full, &full_elf), page_images(&lean, &lean_elf));
        assert_eq!(section_at(&lean, 3), (3, names as u64));
        assert_eq!(&lean[names..names + LINKED_NAMES.len()], LINKED_NAMES);

        // Five headers follow the note at 0x2010. Only the full file has
        // the debug payload after those headers.
        let end = 0x2010 + 5 * 64;
        assert_eq!(section_at(&full, 2), (1, end as u64));
        assert_eq!(&full[end..], &[0xDB; 0x31]);
        assert_eq!(section_at(&lean, 2), (8, end as u64));
        assert_eq!(lean.len(), end);
    }

    #[test]
    fn a_kernel_file_with_a_section_partly_loaded_is_refused() {
        let mut linked = linked_kernel_file();
        let header = get_u64(&linked, 40) as usize + 64 * 2;
        set_u64(&mut linked, header + 24, 0x2008);
        let error = split_kernel(&linked).expect_err("refused");
        assert_eq!(error, "section 2 is partly loaded or outside the file");
        let mut linked = linked_kernel_file();
        let past = linked.len() as u64;
        set_u64(&mut linked, 40, past);
        let error = split_kernel(&linked).expect_err("refused");
        assert_eq!(
            error,
            "the kernel's section header table is not as the linker writes it"
        );
    }

    /// [`linked_kernel_file`] with the debug section's `sh_addralign` (gABI
    /// ch. 4, "Sections": the eight bytes at 48 of its header) set to
    /// `align`.
    fn linked_with_debug_alignment(align: u64) -> Vec<u8> {
        let mut linked = linked_kernel_file();
        let header = get_u64(&linked, 40) as usize + 64 * 2;
        set_u64(&mut linked, header + 48, align);
        linked
    }

    #[test]
    fn a_moved_section_is_placed_at_its_alignment_in_both_files() {
        // Unaligned, the debug section would follow the names at 0x2172.
        let (full, lean) = split_kernel(&linked_with_debug_alignment(16)).expect("splits");
        let unaligned = 0x2150 + LINKED_NAMES.len();
        assert_eq!(unaligned, 0x2172);
        assert_eq!(section_at(&full, 2), (1, 0x2180));
        assert_eq!(section_at(&lean, 2), (8, 0x2180));
        assert!(full[unaligned..0x2180].iter().all(|&byte| byte == 0));
        assert_eq!(full.len(), 0x2180 + 0x31);
        assert!(full[0x2180..].iter().all(|&byte| byte == 0xDB));
    }

    #[test]
    fn section_alignments_of_none_and_powers_of_two_are_accepted() {
        // gABI ch. 4, "Sections": 0 and 1 both mean no alignment.
        for (align, at) in [(0, 0x2172), (1, 0x2172), (8, 0x2178)] {
            let (full, _) = split_kernel(&linked_with_debug_alignment(align))
                .unwrap_or_else(|error| panic!("alignment {align}: {error}"));
            assert_eq!(section_at(&full, 2), (1, at), "alignment {align}");
        }
    }

    #[test]
    fn a_section_alignment_that_is_too_large_is_refused() {
        for align in [u64::MAX, 1 << 63, 1 << 40] {
            let error = split_kernel(&linked_with_debug_alignment(align)).expect_err("refused");
            let expected = if align.is_power_of_two() {
                format!("section 2 has alignment {align:#x}, more than 0x1000")
            } else {
                format!("section 2 has alignment {align:#x}, which is not a power of two")
            };
            assert_eq!(error, expected);
        }
    }

    #[test]
    fn a_section_alignment_that_is_not_a_power_of_two_is_refused() {
        let error = split_kernel(&linked_with_debug_alignment(3)).expect_err("refused");
        assert_eq!(
            error,
            "section 2 has alignment 0x3, which is not a power of two"
        );
    }

    #[test]
    fn a_kernel_file_whose_moved_sections_share_bytes_is_refused() {
        // The debug section made to cover everything after the loaded
        // contents, the names included, which are moved first: together
        // they take more than follows the loaded contents.
        let mut linked = linked_kernel_file();
        let header = get_u64(&linked, 40) as usize + 64 * 2;
        let rest = linked.len() as u64 - 0x2010;
        set_u64(&mut linked, header + 32, rest);
        let error = split_kernel(&linked).expect_err("refused");
        assert_eq!(
            error,
            "section 2 and the sections moved before it take more bytes than follow the loaded contents"
        );
    }

    #[test]
    fn reproducible_rule_checks_all_three_outputs_and_cleans_up() {
        use super::{REPRO_INPUTS, check_reproducible, full_kernel, lean_kernel, linked_kernel};
        use std::{fs, rc::Rc};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        for case in [
            "equal",
            "linker's",
            "full",
            "lean",
            "failed build",
            "missing",
        ] {
            let parent = std::env::temp_dir().join(format!(
                "bismuth-repro-rule-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&parent).unwrap();
            let fixture = Fixture(parent);
            let here = fixture.0.join("source");
            let there = fixture.0.join("copy");
            fs::create_dir(&here).unwrap();
            fs::write(here.join("marker"), case).unwrap();

            let calls = Rc::new(RefCell::new(Vec::new()));
            let recorded = Rc::clone(&calls);
            let source = here.clone();
            let copy = there.clone();
            let build = move |root: &Path, features: &[&str]| {
                assert!(features.is_empty());
                assert!(root == source || root == copy);
                recorded.borrow_mut().push(root.to_owned());
                assert_eq!(fs::read_to_string(root.join("marker")).unwrap(), case);
                if root == copy && case == "failed build" {
                    return Err("second build failed".into());
                }
                fs::create_dir_all(linked_kernel(root).parent().unwrap()).unwrap();
                for (name, path, bytes) in [
                    ("linker's", linked_kernel(root), "linked"),
                    ("full", full_kernel(root), "full"),
                    ("lean", lean_kernel(root), "abc"),
                ] {
                    if root == copy && case == "missing" && name == "full" {
                        continue;
                    }
                    let mut output = bytes.as_bytes().to_vec();
                    if root == copy && case == name {
                        output[0] ^= 1;
                    }
                    fs::write(path, output).unwrap();
                }
                Ok(lean_kernel(root))
            };
            REPRO_INPUTS.set(Some((here.clone(), there.clone(), Box::new(build))));
            let result = check_reproducible();
            assert_eq!(*calls.borrow(), [here, there.clone()]);
            assert!(!there.exists(), "copy left after {case}");
            match case {
                "equal" => assert_eq!(result, Ok(
                    "the same kernel files from another folder (linker's 6 bytes, full 4 bytes, lean 3 bytes)".into()
                )),
                "failed build" => assert_eq!(result, Err("second build failed".into())),
                "missing" => {
                    let error = result.unwrap_err();
                    assert!(error.starts_with(&format!("could not read {}: ", full_kernel(&there).display())), "{error}");
                }
                name => {
                    let size = match name {
                        "linker's" => 6,
                        "full" => 4,
                        "lean" => 3,
                        _ => unreachable!(),
                    };
                    assert_eq!(result, Err(format!(
                        "the {name} kernel file differs when built in {}: {size} bytes here, {size} there",
                        there.display()
                    )));
                }
            }
        }
    }

    #[test]
    fn the_remap_names_the_folder_as_a_toml_string() {
        assert_eq!(
            remap_config(Path::new(r#"C:\a "b"\c"#)).expect("formats"),
            r#"target.x86_64-unknown-none.rustflags=["--remap-path-prefix=C:\\a \"b\"\\c=."]"#
        );
        assert!(remap_config(Path::new("/a\nb")).is_err());
    }

    #[test]
    fn the_normal_scenario_expects_the_sum_of_the_file_laid_out_in_pages() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        // Both segments fill their pages straight from the file, so the
        // pages hold exactly the file.
        let mut sum = bismuth_elf::place::Fnv1a::new();
        sum.add(&kernel);
        assert_eq!(
            normal.lines[2],
            format!(
                "BISMUTH KERNEL COPIED segments=2 pages=2 sum={:#x}",
                sum.value()
            )
        );
    }

    #[test]
    fn the_placed_lines_expect_the_copied_sum_and_each_segments_permissions() {
        let kernel = two_segment_kernel();
        let all = scenarios(&kernel).expect("scenarios");
        let normal = &all[0];
        let copied = normal.lines[2]
            .strip_prefix("BISMUTH KERNEL COPIED ")
            .expect("copied");
        assert_eq!(
            normal.lines[3],
            format!("BISMUTH KERNEL PLACED {copied} perms=r--,r-x wp=?")
        );
        // The kernel's pages read through the map sum as copied.
        let sum = copied.rsplit("sum=").next().expect("a sum");
        assert_eq!(
            normal.lines[4],
            format!(
                "BISMUTH PHYSICAL MAP base=0xffff800000000000 reach=[reach:256..=256]MiB \
                 blocks=[blocks:128..=128] tables=[tables:2..=2] sum={sum}"
            )
        );
        assert_eq!(normal.lines[5], "Bismuth kernel addresses checked.");
        // The code grown from one page to three, the two new ones zero.
        let long = &all[8];
        assert_eq!(long.exit_code, KERNEL_SUCCESS_EXIT);
        let file = long.kernel.as_deref().expect("has a file");
        // The pages hold the patched file, then zeros.
        let mut sum = bismuth_elf::place::Fnv1a::new();
        sum.add(file);
        sum.add(&[0; 0x2000]);
        assert_eq!(
            long.lines[2],
            format!(
                "BISMUTH KERNEL COPIED segments=2 pages=4 sum={:#x}",
                sum.value()
            )
        );
        let elf = bismuth_elf::Elf::parse(file).expect("valid");
        assert_eq!(long.lines[3], placed_line(file, &elf));
        assert!(long.lines[3].contains(" pages=4 "), "{}", long.lines[3]);
        assert_eq!(&long.lines[1], &normal.lines[1]);
    }

    #[test]
    fn the_legacy_handoff_refusal_stops_at_takeover() {
        let kernel = two_segment_kernel();
        let boot = PathBuf::from("legacy.efi");
        let mut scenario = super::legacy_handoff_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(scenario.name, "legacy-handoff");
        assert_eq!(scenario.boot, Some(boot));
        assert_eq!(scenario.exit_code, 67);
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        assert_eq!(scenario.lines[..10], normal.lines[..10]);
        let reason = "BISMUTH KERNEL HANDOFF ERROR: version 1.0 has no physical map";
        assert_eq!(scenario.lines[9..], [super::TABLES_MARKER, reason]);
        // Exercise the real absence checks with just the final two lines.
        scenario.lines.drain(..9);
        let stopped = format!("{}\n{reason}\n", super::TABLES_MARKER);
        assert!(boot_failure(&scenario, Some(67), &stopped).is_none());
        for extra in [
            "BISMUTH KERNEL MEMORY regions=12",
            "BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff800000000000",
            "BISMUTH KERNEL PHYSICAL MAP blocks=128",
            "BISMUTH KERNEL ACPI processors=1",
            "BISMUTH KERNEL FRAMES covered=64838",
            "BISMUTH KERNEL FAULT vector=14",
            "BISMUTH KERNEL OK",
        ] {
            assert!(
                boot_failure(&scenario, Some(67), &format!("{stopped}{extra}\n")).is_some(),
                "{extra}"
            );
        }
    }

    #[test]
    fn the_started_scenarios_expect_the_jump_then_the_kernels_line() {
        let kernel = two_segment_kernel();
        let all = scenarios(&kernel).expect("scenarios");
        let jump = "BISMUTH KERNEL JUMP entry=0xffffffff80001040 stack=0xffffffff80000000 \
                    handoff=0xffffffff7ffe0000";
        // The kernel's own: its segments' pages, 16 of stack, 54 of tables
        // and the physical map's tables, as the boot stage's line names them.
        for (scenario, kernel) in [(&all[0], 2 + 16 + 54), (&all[8], 4 + 16 + 54)] {
            assert_eq!(scenario.lines.len(), 33, "{}", scenario.name);
            assert_eq!(scenario.memory, "256M");
            assert!(scenario.lines[4].starts_with("BISMUTH PHYSICAL MAP "));
            assert_eq!(scenario.lines[5], "Bismuth kernel addresses checked.");
            // The display, before boot services end, its resolution named.
            assert_eq!(
                scenario.lines[6],
                "BISMUTH DISPLAY mode=[0..=1000] of [1..=1000] width=[width:1280..=1280] \
                 height=[height:800..=800] format=1 per-line=1280 masks=0x0,0x0,0x0,0x0 \
                 base=0x80000000 size=4096000"
            );
            assert_eq!(
                scenario.lines[7],
                "BISMUTH FIRMWARE LEFT descriptors=[1..=512] usable=[usable:40000..=60000] bs=0"
            );
            assert_eq!(scenario.lines[8], jump);
            assert_eq!(scenario.lines[9], "BISMUTH KERNEL TABLES OK");
            assert_eq!(
                scenario.lines[10],
                format!(
                    "BISMUTH KERNEL MEMORY regions=[16..=256] usable=[=usable] \
                     kernel=[=tables+{kernel}]"
                )
            );
            assert_eq!(
                scenario.lines[11],
                "BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff800000000000"
            );
            assert_eq!(
                scenario.lines[12],
                "BISMUTH KERNEL PHYSICAL MAP blocks=[=blocks] tables=[=tables] reach=[=reach]MiB \
                 frame=[proof-frame:1..=65535] stack=[1..=24576]"
            );
            assert_eq!(
                scenario.lines[13],
                "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
                 ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=[acpi_tables:1..=64] \
                 read=[=acpi_tables] skipped=0 stack=[1..=24576]"
            );
            // The boot stage's usable pages less the count held back below
            // 1 MiB, and the free and in-use pages held to the leak test's.
            assert_eq!(
                scenario.lines[14],
                "BISMUTH KERNEL FRAMES covered=[40000..=65536] held=[held:1..=256] \
                 usable=[=usable-held] free=[free:39738..=65536] in-use=[inuse:3..=6] \
                 bitmap=[hex>=100000]"
            );
            // Then the switch, one frame, and the device mapping, three,
            // which the leak test, run after them, counts in use.
            assert_eq!(
                scenario.lines[15],
                "BISMUTH KERNEL ADDRESS SPACE root=[hex] dropped=[1..=256] checked=35 frames=1"
            );
            assert_eq!(
                scenario.lines[16],
                "BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000 register=0x50014 \
                 version=0x14 entries=6 pat=0x7040600070406 frames=3 in-use=[=inuse+4]"
            );
            assert_eq!(
                scenario.lines[17],
                "BISMUTH KERNEL LEAK TEST frames=2048 before=[=free-4] during=[=free-2052] \
                 after=[=free-4] in-use=[=inuse+4] recount=[=free-4]"
            );
            // Then the controllers and the timer, with the HPET.
            assert_eq!(
                scenario.lines[18],
                "BISMUTH KERNEL PIC base=0x20 masks=0xff,0xff"
            );
            assert_eq!(
                scenario.lines[19],
                "BISMUTH KERNEL LAPIC id=0 msr=0xfee00900 spurious=0x1ff timer=0x10030 \
                 lint0=0x10700 lint1=0x400 error=0x10031 esr=0x0 others=2 returned=1"
            );
            assert_eq!(
                scenario.lines[20],
                "BISMUTH KERNEL IOAPIC id=0 at=0xfec00000 gsi=0 version=0x20 \
                 inputs=[inputs:1..=120] masked=[=inputs]"
            );
            assert_eq!(
                scenario.lines[21],
                "BISMUTH KERNEL CLOCK hpet at=0xfed00000 period=10000000 bits=64 started=1 \
                 timers=3 checked=[1..=3] hpet=[9900000..=1000000000]ns \
                 pit=[9900000..=1000000000]ns"
            );
            assert_eq!(
                scenario.lines[22],
                "BISMUTH KERNEL TIMER clock=hpet lapic=[59375000..=65625000] measured=[2..=5] \
                 wide=[0..=5] agreed=[0..=1] divide=16 asked=100 count=[593750..=656250] \
                 ticks=10 elapsed=[70000..=2000000]us stack=[1..=16384]"
            );
            // Then the walk of the PCI buses: the MCFG's one entry, the five
            // functions of QEMU's machine, and the walk's line, its frames in
            // use held to the leak test's: the I/O controller's and the
            // HPET's pages share the local controller's last-level table,
            // and bus 0 after them still fits in it.
            assert_eq!(
                scenario.lines[23],
                "BISMUTH KERNEL PCI ECAM segment=0000 base=0xe0000000 buses=00-ff"
            );
            for (line, function) in scenario.lines[24..29].iter().zip(DEFAULT_FUNCTIONS) {
                assert_eq!(*line, format!("BISMUTH KERNEL PCI {function}"));
            }
            assert_eq!(
                scenario.lines[29],
                "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=5 skipped=0 hosts=0 \
                 frames=0 in-use=[=inuse+4] stack=[1..=32768]"
            );
            // Then no NVMe controller: the default machine has none.
            assert_eq!(scenario.lines[30], NO_NVME);
            // Then the screen, mapped after the three controllers' pages and
            // bus 0's MiB, from 0x103000: its 4,096,000 bytes reach from the
            // first last-level table, which they share, through the second
            // into a third, so two more tables.
            assert_eq!(
                scenario.lines[31],
                "BISMUTH KERNEL SCREEN width=[=width] height=[=height] format=bgr scale=1 \
                 cells=160x50 fb=0x80000000 at=0xffff808000103000 frames=2 in-use=[=inuse+6] \
                 replayed=[1..=4096] lost=0"
            );
            assert_eq!(scenario.lines[32], "BISMUTH KERNEL OK");
            assert_eq!(scenario.exit_code, 65);
        }
        // The boot with memory above 4 GiB: other figures, the same lines.
        let large = with_frames(
            with_acpi(
                started_on("large-memory", &kernel, KERNEL_MARKER, 65, &LARGE).expect("scenario"),
                1,
            ),
            &LARGE,
        );
        assert_eq!(large.memory, "5G");
        assert_eq!(large.lines.len(), 33);
        assert!(large.lines[4].contains(
            "reach=[reach:7168..=7168]MiB blocks=[blocks:2560..=2560] tables=[tables:6..=6]"
        ));
        assert!(large.lines[7].contains("usable=[usable:1200000..=1310720]"));
        assert!(
            large.lines[12].ends_with("frame=[proof-frame:1048576..=1835007] stack=[1..=24576]"),
            "{}",
            large.lines[12]
        );
        assert_eq!(
            large.lines[14],
            "BISMUTH KERNEL FRAMES covered=[1200000..=1835008] held=[held:1..=256] \
             usable=[=usable-held] free=[free:1199630..=1835008] in-use=[inuse:74..=114] \
             bitmap=[hex>=100000]"
        );
        for at in [
            1, 2, 3, 5, 6, 8, 9, 10, 11, 13, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
            28, 29, 30, 31, 32,
        ] {
            assert_eq!(large.lines[at], all[0].lines[at], "line {at}");
        }
        // Two processors: only the expected processor count changes.
        let processors = processors_scenario(&kernel).expect("scenario");
        assert_eq!(processors.processors, Some("2,maxcpus=4"));
        assert_eq!(processors.lines.len(), 33);
        assert_eq!(
            processors.lines[13],
            all[0].lines[13].replacen("processors=1", "processors=2", 1)
        );
        assert_eq!(processors.lines[..13], all[0].lines[..13]);
        assert_eq!(processors.lines[14..], all[0].lines[14..]);
        // Captured FIRMWARE LEFT and FRAMES lines from each configuration.
        for (scenario, left, frames) in [
            (
                &all[0],
                "descriptors=103 usable=52378",
                "covered=64838 held=160 usable=52218 free=52213 in-use=5",
            ),
            (
                &processors,
                "descriptors=105 usable=52321",
                "covered=64790 held=159 usable=52162 free=52157 in-use=5",
            ),
            (
                &large,
                "descriptors=104 usable=1297558",
                "covered=1834752 held=160 usable=1297398 free=1297285 in-use=113",
            ),
            // The hosted firmware leaves a different number of low pages usable.
            (
                &all[0],
                "descriptors=130 usable=52866",
                "covered=64887 held=159 usable=52707 free=52702 in-use=5",
            ),
            (
                &processors,
                "descriptors=124 usable=52808",
                "covered=64839 held=158 usable=52650 free=52645 in-use=5",
            ),
            (
                &large,
                "descriptors=133 usable=1298046",
                "covered=1834752 held=159 usable=1297887 free=1297774 in-use=113",
            ),
        ] {
            let lines = [scenario.lines[7].clone(), scenario.lines[14].clone()];
            let printed = format!(
                "BISMUTH FIRMWARE LEFT {left} bs=0\nBISMUTH KERNEL FRAMES {frames} bitmap=0x0000000000100000\n"
            );
            assert!(super::seen_lines(&lines, &printed).is_ok(), "{printed}");
        }
        assert!(all.iter().all(|s| s.processors.is_none()));
        // The kernel exits now, so nothing expects the boot stage's success.
        assert!(all.iter().all(|s| s.exit_code != QEMU_SUCCESS_EXIT));
        assert!(all.iter().all(|s| s.fault.is_none()));
        // Only the scenarios that reach the kernel leave the firmware.
        let leaving: Vec<_> = all
            .iter()
            .filter(|s| s.lines.iter().any(|l| l.contains("FIRMWARE")))
            .map(|s| s.name)
            .collect();
        assert_eq!(leaving, ["normal", "long-segment"]);
        let panic = panic_scenario(&kernel).expect("scenario");
        assert_eq!(panic.name, "kernel-panic");
        // It panics once the `MEMORY` line is out, before the map's check
        // and the line that announces it.
        assert_eq!(panic.lines.len(), 12);
        assert_eq!(panic.lines[..11], all[0].lines[..11]);
        assert_eq!(panic.lines[11..], ["BISMUTH KERNEL PANIC"]);
        assert_eq!(panic.absent, ["BISMUTH KERNEL OK"]);
        assert_eq!(panic.exit_code, 67);
        let damaged = damaged_handoff_scenario(&kernel, "damaged.efi".into()).expect("scenario");
        assert_eq!(damaged.name, "damaged-handoff");
        // The tables are loaded before the hand-off is read.
        assert_eq!(damaged.lines[..10], all[0].lines[..10]);
        assert_eq!(
            damaged.lines[10..],
            ["BISMUTH KERNEL HANDOFF ERROR: the marker is wrong"]
        );
        assert_eq!(damaged.absent, ["BISMUTH KERNEL OK"]);
        assert_eq!(damaged.boot.as_deref(), Some(Path::new("damaged.efi")));
        assert_eq!(damaged.exit_code, 67);
        let map = damaged_map_scenario(&kernel, "map.efi".into()).expect("scenario");
        assert_eq!(map.name, "damaged-physical-map");
        assert_eq!(map.lines[..10], all[0].lines[..10]);
        assert_eq!(
            map.lines[10..],
            ["BISMUTH KERNEL HANDOFF ERROR: the physical map's fields are bad"]
        );
        assert_eq!(map.absent, ["BISMUTH KERNEL OK"]);
        assert_eq!(map.boot.as_deref(), Some(Path::new("map.efi")));
        // The map's base moved under top-level entry 257, where nothing is
        // mapped: the kernel says where it is about to check the map, and
        // its first read through it faults there.
        let moved = moved_map_scenario(&kernel, "moved.efi".into()).expect("scenario");
        assert_eq!(moved.name, "moved-physical-map");
        assert_eq!(moved.lines[..11], all[0].lines[..11]);
        assert_eq!(
            moved.lines[11..],
            ["BISMUTH KERNEL CHECKING PHYSICAL MAP base=0xffff808000000000"]
        );
        assert_eq!(moved.absent, ["BISMUTH KERNEL OK"]);
        assert_eq!(moved.boot.as_deref(), Some(Path::new("moved.efi")));
        assert_eq!(moved.exit_code, 67);
        let fault = moved.fault.as_ref().expect("a fault");
        assert_eq!(fault.start, "BISMUTH KERNEL FAULT vector=14 #PF error=0x0");
        assert_eq!(
            fault.cr2,
            Some(0xFFFF_8080_0000_0000..0xFFFF_8100_0000_0000)
        );
        assert_eq!(fault.rsp, STACK_BOTTOM..STACK_TOP);
        assert!(fault.rip.is_some());
        assert_eq!(map.exit_code, 67);
        // Only they boot another image.
        assert!(all.iter().all(|s| s.boot.is_none()) && panic.boot.is_none());
    }

    #[test]
    fn the_timer_scenarios_expect_their_clock_or_their_error() {
        use super::kernel_timing as timing;
        // The expected lines are worked out from the kernel's own figures.
        assert_eq!(TIMER_ASKED_HZ, timing::ASKED_HZ);
        assert_eq!(TIMER_TICKS, timing::TICKS);
        assert_eq!(TIMER_LEAST_PERCENT, timing::LEAST_PERCENT);
        let (_, least) = timing::elapsed_bounds(timing::TICKS, timing::ASKED_HZ).expect("bounds");
        // The boot test's most is well inside the kernel's own wait.
        const { assert!(TIMER_ELAPSED_MOST_US * 1000 < timing::TICKS_WAIT_NS) };
        const { assert!(CLOCK_CHECK_NS.0 < timing::CHECK_NS) };
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        assert!(
            normal.lines[22].contains(&format!(
                "elapsed=[{}..={TIMER_ELAPSED_MOST_US}]us",
                least / 1000
            )),
            "{}",
            normal.lines[22]
        );
        assert_eq!(timer_lines(Reference::Hpet)[..], normal.lines[18..23]);
        // Without an HPET: the interval timer, and the same lines else.
        let no_hpet = no_hpet_scenario(&kernel).expect("scenario");
        assert_eq!(no_hpet.machine, Some("hpet=off"));
        assert_eq!(no_hpet.lines.len(), normal.lines.len());
        assert_eq!(no_hpet.lines[..21], normal.lines[..21]);
        assert_eq!(
            no_hpet.lines[21],
            "BISMUTH KERNEL CLOCK pit channel=2 checked=0"
        );
        assert_eq!(
            no_hpet.lines[22],
            normal.lines[22].replacen("clock=hpet", "clock=pit", 1)
        );
        // Then the walk of the PCI buses, as on the normal boot: the HPET
        // left out does not move bus 0 out of the first last-level table.
        // No NVMe controller there either.
        assert_eq!(no_hpet.lines[23..31], normal.lines[23..31]);
        // But it moves the screen a page sooner, from 0x102000, into the
        // same tables: the frames are the normal boot's.
        assert_eq!(
            no_hpet.lines[31],
            "BISMUTH KERNEL SCREEN width=[=width] height=[=height] format=bgr scale=1 \
             cells=160x50 fb=0x80000000 at=0xffff808000102000 frames=2 in-use=[=inuse+6] \
             replayed=[1..=4096] lost=0"
        );
        assert_eq!(
            no_hpet.lines[31],
            normal.lines[31].replace("at=0xffff808000103000", "at=0xffff808000102000")
        );
        assert_eq!(no_hpet.lines[32], "BISMUTH KERNEL OK");
        assert_eq!(no_hpet.exit_code, 65);
        // Without any clock: up to the I/O controller, then the error.
        let no_clock = no_clock_scenario(&kernel).expect("scenario");
        assert_eq!(no_clock.machine, Some("hpet=off,pit=off"));
        assert_eq!(no_clock.lines[..21], normal.lines[..21]);
        assert_eq!(
            no_clock.lines[21..],
            ["BISMUTH KERNEL TIMER ERROR: the reference clock did not move in 100000 reads"]
        );
        assert_eq!(no_clock.exit_code, 67);
        assert_eq!(no_clock.absent, ["BISMUTH KERNEL OK"]);
        // A timer left masked: up to the clock line, then the bounded wait's
        // end, after 2 s.
        let masked = timer_masked_scenario(&kernel).expect("scenario");
        assert_eq!(masked.machine, None);
        assert_eq!(masked.lines[..22], normal.lines[..22]);
        assert_eq!(
            masked.lines[22..],
            [format!(
                "BISMUTH KERNEL TIMER ERROR: no tick within {} us",
                timing::FIRST_TICK_WAIT_NS / 1000
            )]
        );
        assert_eq!(masked.exit_code, 67);
        assert_eq!(masked.absent, ["BISMUTH KERNEL OK"]);
        // Every other scenario runs on the plain machine.
        assert!(
            scenarios(&kernel)
                .expect("scenarios")
                .iter()
                .all(|s| s.machine.is_none())
        );
    }

    #[test]
    fn each_acpi_scenario_expects_its_own_error_after_the_proof() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let boots = ["a.efi", "b.efi", "c.efi", "d.efi", "e.efi"].map(PathBuf::from);
        let [a, b, c, d, e] = boots.clone();
        let all = acpi_error_scenarios(&kernel, a, b, c, d, e).expect("scenarios");
        let expected = [
            (
                "no-acpi-root",
                "256M",
                0,
                "the hand-off gives no root pointer",
            ),
            (
                "acpi-root-past-reach",
                "256M",
                1,
                "the root pointer at 0x80000000 reaches past the map of physical memory",
            ),
            (
                "acpi-root-in-hole",
                "5G",
                1,
                "the root pointer at 0x80000000 is in a 2 MiB block the map leaves out",
            ),
            (
                "acpi-root-unlisted",
                "256M",
                2,
                "the root pointer at 0xa0000 is in memory the map does not cover",
            ),
            (
                "acpi-root-in-usable-ram",
                "256M",
                3,
                "the root pointer at 0x1000 is not in ACPI memory",
            ),
            (
                "damaged-madt",
                "256M",
                4,
                "the MADT at [hex] fails its checksum",
            ),
        ];
        assert_eq!(all.len(), expected.len());
        for (scenario, (name, memory, boot, reason)) in all.iter().zip(expected) {
            assert_eq!(scenario.name, name);
            assert_eq!(scenario.memory, memory, "{name}");
            assert_eq!(scenario.boot.as_ref(), Some(&boots[boot]), "{name}");
            assert_eq!(scenario.exit_code, 67, "{name}");
            assert_eq!(scenario.absent, ["BISMUTH KERNEL OK"], "{name}");
            // The proof's line, then the error in place of the ACPI line.
            assert_eq!(scenario.lines.len(), 14, "{name}");
            assert!(scenario.lines[12].starts_with("BISMUTH KERNEL PHYSICAL MAP blocks="));
            assert_eq!(
                scenario.lines[13],
                format!("BISMUTH KERNEL ACPI ERROR: {reason}")
            );
            if memory == "256M" {
                assert_eq!(scenario.lines[..13], normal.lines[..13], "{name}");
            }
        }
        // The damaged table's address is the firmware's; any is matched.
        let line = &all[5].lines[13];
        assert!(super::line_matches(
            line,
            "BISMUTH KERNEL ACPI ERROR: the MADT at 0xf778000 fails its checksum"
        ));
    }

    #[test]
    fn the_skipped_table_scenario_adds_its_line_and_counts_it() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let boot = PathBuf::from("moved-table.efi");
        let skipped =
            super::listed_table_skipped_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(skipped.boot, Some(boot));
        assert_eq!(skipped.exit_code, 65);
        assert_eq!(skipped.lines.len(), normal.lines.len() + 1);
        assert_eq!(skipped.lines[..13], normal.lines[..13]);
        assert_eq!(
            skipped.lines[13],
            "BISMUTH KERNEL ACPI SKIPPED entry 0: the table at 0xa0000 is in memory the map \
             does not cover"
        );
        assert!(super::line_matches(
            &skipped.lines[14],
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=5 skipped=1 \
             stack=16328"
        ));
        assert!(!super::line_matches(
            &skipped.lines[14],
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=6 skipped=0 \
             stack=16328"
        ));
        assert_eq!(skipped.lines[15..], normal.lines[14..]);
        // A damaged MADT listed first: the same, with its own skip line.
        let boot = PathBuf::from("damaged-madt-copy.efi");
        let copy = super::madt_copy_refused_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(
            (copy.name, copy.boot.clone(), copy.exit_code),
            ("madt-copy-refused", Some(boot), 65)
        );
        assert_eq!(copy.lines[..13], normal.lines[..13]);
        assert!(super::line_matches(
            &copy.lines[13],
            "BISMUTH KERNEL ACPI SKIPPED entry 0: the MADT at 0xf779000 fails its checksum"
        ));
        assert_eq!(copy.lines[14..], skipped.lines[14..]);
    }

    #[test]
    fn the_limited_skip_lines_scenario_expects_eight_lines_then_the_count() {
        assert_eq!(super::SKIP_LINES, super::kernel_acpi::SKIPS_SHOWN);
        assert_eq!(super::SKIP_LINES, 8);
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let boot = PathBuf::from("unreadable-tables.efi");
        let limited = super::skip_lines_limited_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(
            (limited.name, limited.boot.clone(), limited.exit_code),
            ("skip-lines-limited", Some(boot), 65)
        );
        assert_eq!(limited.lines[..13], normal.lines[..13]);
        for entry in 0..8 {
            assert_eq!(
                limited.lines[13 + entry],
                format!(
                    "BISMUTH KERNEL ACPI SKIPPED entry {entry}: the table at 0xa0000 is in memory \
                     the map does not cover"
                )
            );
        }
        assert_eq!(limited.lines[21], "BISMUTH KERNEL ACPI SKIPPED 1 more");
        // QEMU's six tables but the FACP, after the nine.
        let printed = "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
                       ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=14 read=5 skipped=9 \
                       stack=16328";
        assert!(super::line_matches(&limited.lines[22], printed));
        assert!(!super::line_matches(
            &limited.lines[22],
            &printed.replace("read=5", "read=6")
        ));
        assert_eq!(limited.lines[23..], normal.lines[14..]);
        // A ninth skip line fails it.
        assert_eq!(
            limited.absent,
            [
                "BISMUTH KERNEL ACPI SKIPPED entry 8: the table at 0xa0000 is in memory the map \
              does not cover"
            ]
        );
    }

    #[test]
    fn the_acpi_line_holds_the_readings_stack_to_its_bound() {
        let line = super::acpi_line(1);
        let printed = "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
                       ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=6 skipped=0 \
                       stack=16328";
        assert!(super::line_matches(&line, printed));
        assert!(super::line_matches(
            &line,
            &printed.replace("16328", "24576")
        ));
        assert!(!super::line_matches(
            &line,
            &printed.replace("16328", "24577")
        ));
        assert!(!super::line_matches(&line, &printed.replace("16328", "0")));
        // Without the figure, as before, it fails.
        assert!(!super::line_matches(
            &line,
            printed.trim_end_matches(" stack=16328")
        ));
    }

    #[test]
    fn the_refused_mcfg_scenario_walks_nothing_and_says_why() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let boot = PathBuf::from("damaged-mcfg.efi");
        let refused = super::mcfg_refused_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(
            (refused.name, refused.boot.clone(), refused.exit_code),
            ("mcfg-refused", Some(boot), 65)
        );
        assert!(super::line_matches(
            &refused.lines[13],
            "BISMUTH KERNEL ACPI SKIPPED entry 3: the MCFG at 0xf776000 fails its checksum"
        ));
        let walk = super::line_starting(&refused, "BISMUTH KERNEL PCI ").expect("walk");
        assert_eq!(
            refused.lines[walk],
            "BISMUTH KERNEL PCI NO MCFG: the MCFG at [hex] fails its checksum"
        );
        assert_eq!(
            refused.lines[walk + 1],
            "BISMUTH KERNEL PCI WALK entries=0 buses=0 functions=0 skipped=0 hosts=0 frames=0 \
             in-use=[=inuse+4] stack=[1..=32768]"
        );
        assert_eq!(refused.lines[walk + 2], super::NO_NVME);
        // Its screen comes a MiB sooner in the device area than a normal
        // boot's, after the buses' MiB that is not mapped.
        let screen = super::line_starting(&refused, "BISMUTH KERNEL SCREEN ").expect("screen");
        assert_eq!(
            refused.lines[screen],
            super::screen_line(super::device_area_before_screen(true, 0), 4)
        );
        assert_ne!(refused.lines[screen], super::default_screen_line());
        assert_eq!(refused.lines.last(), normal.lines.last());
        // Every line but the skip, the ACPI line, the walk's and the
        // screen's is a normal boot's.
        assert_eq!(refused.lines.len(), normal.lines.len() + 1 - 5);
    }

    #[test]
    fn the_refused_hpet_scenario_falls_back_to_the_interval_timer_and_says_why() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let no_hpet = super::no_hpet_scenario(&kernel).expect("scenario");
        let boot = PathBuf::from("damaged-hpet.efi");
        let refused = super::hpet_refused_scenario(&kernel, boot.clone()).expect("scenario");
        assert_eq!(
            (refused.name, refused.boot.clone(), refused.exit_code),
            ("hpet-refused", Some(boot), 65)
        );
        // On the machine as QEMU makes it, HPET and all.
        assert_eq!(refused.machine, None);
        assert_eq!(refused.lines[..13], normal.lines[..13]);
        assert_eq!(
            refused.lines[13],
            "BISMUTH KERNEL ACPI SKIPPED entry 2: the HPET table at [hex] fails its checksum"
        );
        assert!(super::line_matches(
            &refused.lines[13],
            "BISMUTH KERNEL ACPI SKIPPED entry 2: the HPET table at 0xf777000 fails its checksum"
        ));
        assert!(super::line_matches(
            &refused.lines[14],
            "BISMUTH KERNEL ACPI processors=1 more=0 lapic=0xfee00000 ioapics=1 \
             ioapic=0xfec00000 overrides=5 pic=1 x2nmis=0 listed=6 read=5 skipped=1 \
             stack=16328"
        ));
        // Then a normal boot's lines up to the I/O controller's, the
        // fallback line with the same reason, and the interval timer's
        // clock and timer lines, as without an HPET.
        assert_eq!(refused.lines[15..22], normal.lines[14..21]);
        assert_eq!(
            refused.lines[22],
            "BISMUTH KERNEL CLOCK FALLBACK to the interval timer: the HPET table at [hex] fails \
             its checksum"
        );
        assert_eq!(refused.lines[23..25], no_hpet.lines[21..23]);
        assert_eq!(
            refused.lines[23],
            "BISMUTH KERNEL CLOCK pit channel=2 checked=0"
        );
        // The rest as without an HPET: no HPET page, so the screen a page
        // sooner.
        assert_eq!(refused.lines[25..], no_hpet.lines[23..]);
        assert_eq!(
            refused.lines.last().map(String::as_str),
            Some("BISMUTH KERNEL OK")
        );
        assert_eq!(refused.lines.len(), normal.lines.len() + 2);
    }

    #[test]
    fn the_screen_line_is_held_to_the_display_line_and_the_frames() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let expected = [6, 7, 14, 17, 31].map(|at| normal.lines[at].clone());
        assert!(expected[4].starts_with("BISMUTH KERNEL SCREEN "));
        // What a 256 MiB boot printed: its screen mapped after the three
        // controllers' pages and bus 0, taking two more tables.
        let display = "BISMUTH DISPLAY mode=0 of 30 width=1280 height=800 format=1 per-line=1280 \
                       masks=0x0,0x0,0x0,0x0 base=0x80000000 size=4096000";
        let left = "BISMUTH FIRMWARE LEFT descriptors=103 usable=52607 bs=0";
        let frames = "BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52447 free=52442 \
                      in-use=5 bitmap=0x0000000000100000";
        let leak = "BISMUTH KERNEL LEAK TEST frames=2048 before=52438 during=50390 after=52438 \
                    in-use=9 recount=52438";
        let screen = "BISMUTH KERNEL SCREEN width=1280 height=800 format=bgr scale=1 cells=160x50 \
                      fb=0x80000000 at=0xffff808000103000 frames=2 in-use=11 replayed=1970 lost=0";
        let seen = |display: &str, screen: &str| {
            let printed = format!("{display}\n{left}\n{frames}\n{leak}\n{screen}\n");
            super::seen_lines(&expected, &printed).is_ok()
        };
        assert!(seen(display, screen));
        for screen in [
            screen.replace("width=1280", "width=1024"),
            screen.replace("height=800", "height=768"),
            screen.replace("format=bgr", "format=rgb"),
            screen.replace("scale=1", "scale=2"),
            screen.replace("cells=160x50", "cells=80x25"),
            screen.replace("fb=0x80000000", "fb=0x81000000"),
            // Where it went before the timer and the walk came first, and
            // where it goes without an HPET.
            screen.replace("at=0xffff808000103000", "at=0xffff808000001000"),
            screen.replace("at=0xffff808000103000", "at=0xffff808000102000"),
            screen.replace("frames=2", "frames=1"),
            screen.replace("frames=2", "frames=3"),
            screen.replace("in-use=11", "in-use=10"),
            screen.replace("in-use=11", "in-use=12"),
            screen.replace("replayed=1970", "replayed=0"),
            screen.replace("replayed=1970", "replayed=4097"),
            screen.replace("lost=0", "lost=1"),
        ] {
            assert!(!seen(display, &screen), "{screen}");
        }
        // The resolution is tied to the boot stage's line, which must be
        // QEMU's mode.
        let other = display.replace("width=1280", "width=1024");
        assert!(!seen(&other, &screen.replace("width=1280", "width=1024")));
        for display in [
            display.replace("format=1", "format=0"),
            display.replace("per-line=1280", "per-line=1344"),
            display.replace("base=0x80000000", "base=0x81000000"),
            display.replace("size=4096000", "size=16777216"),
            display.replace("masks=0x0,", "masks=0xff,"),
        ] {
            assert!(!seen(&display, screen), "{display}");
        }
        // Without a display the kernel's line says so, and the boot stage's
        // says why.
        let none = no_display_scenario(&kernel).expect("scenario");
        assert!(none.no_display);
        assert_eq!(
            none.lines[6],
            "BISMUTH DISPLAY none: no graphics output protocol, status 0x800000000000000e"
        );
        assert_eq!(none.lines[29], NO_NVME);
        assert_eq!(none.lines[30], NO_SCREEN);
        assert_without_display_adapter(&none, normal);
        assert!(all_but_capture_have_none(
            &scenarios(&kernel).expect("scenarios")
        ));
    }

    /// That `scenario`, booted without QEMU's standard display adapter, is
    /// `normal` but for the display line, which it replaces, the adapter's
    /// function, which its walk does not find (one function fewer on the
    /// walk's line), and the screen line, which it replaces.
    fn assert_without_display_adapter(scenario: &Scenario, normal: &Scenario) {
        assert_eq!(scenario.lines.len(), normal.lines.len() - 1);
        assert_eq!(
            normal.lines[25],
            format!("BISMUTH KERNEL PCI {}", DEFAULT_FUNCTIONS[1])
        );
        assert_eq!(
            scenario.lines[28],
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=4 skipped=0 hosts=0 frames=0 \
             in-use=[=inuse+4] stack=[1..=32768]"
        );
        let kept = |lines: &[String], skip: &[usize]| -> Vec<String> {
            (0..lines.len())
                .filter(|at| !skip.contains(at))
                .map(|at| lines[at].clone())
                .collect()
        };
        assert_eq!(
            kept(&scenario.lines, &[6, 28, 30]),
            kept(&normal.lines, &[6, 25, 29, 31]),
            "{}",
            scenario.name
        );
        assert_eq!(scenario.lines.last(), normal.lines.last());
    }

    fn all_but_capture_have_none(all: &[Scenario]) -> bool {
        all.iter()
            .all(|s| s.capture.is_none() && !s.no_display && !s.ramfb)
    }

    #[test]
    fn the_ramfb_boot_expects_the_kernels_refusal_and_its_end() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let ramfb = ramfb_scenario(&kernel).expect("scenario");
        assert!(ramfb.ramfb && !ramfb.no_display && ramfb.capture.is_none());
        assert_eq!(ramfb.name, "ramfb");
        assert_eq!(ramfb.exit_code, KERNEL_SUCCESS_EXIT);
        assert_without_display_adapter(&ramfb, normal);
        assert_eq!(ramfb.lines.last().map(String::as_str), Some(KERNEL_MARKER));
        // What a 256 MiB boot with `-vga none -device ramfb` printed.
        let display = "BISMUTH DISPLAY mode=1 of 3 width=800 height=600 format=1 per-line=800 \
                       masks=0x0,0x0,0x0,0x0 base=0xe4cf000 size=3145728";
        let refused = "BISMUTH KERNEL SCREEN ERROR: the range shares a 2 MiB block the map maps \
                       at 0xe4cf000";
        let seen = |display: &str, screen: &str| {
            super::line_matches(&ramfb.lines[6], display)
                && super::line_matches(&ramfb.lines[30], screen)
        };
        assert!(seen(display, refused));
        // The 5 GiB boot's frame buffer, elsewhere: the address is not fixed.
        assert!(seen(
            &display.replace("0xe4cf000", "0x7e4cf000"),
            &refused.replace("0xe4cf000", "0x7e4cf000")
        ));
        let drawn = "BISMUTH KERNEL SCREEN width=800 height=600 format=bgr scale=1 cells=100x37 \
                     fb=0xe4cf000 at=0xffff808000103000 frames=2 in-use=11 replayed=1970 lost=0";
        for (display, screen) in [
            (display, drawn),
            (display, NO_SCREEN),
            (
                display,
                "BISMUTH KERNEL SCREEN ERROR: the range overlaps memory the map covers at \
                 0xe4cf000",
            ),
            (&display.replace("width=800", "width=1280"), refused),
            (&display.replace("size=3145728", "size=1920000"), refused),
            (
                "BISMUTH DISPLAY none: no graphics output protocol, status 0x800000000000000e",
                refused,
            ),
        ] {
            assert!(!seen(display, screen), "{display} / {screen}");
        }
    }

    #[test]
    fn nvme_1k_refuses_the_namespace_after_identifying_the_controller() {
        let cases = pci_scenarios(&two_segment_kernel()).unwrap();
        let run = cases
            .iter()
            .find(|r| r.name == "nvme-1k")
            .expect("missing namespace refusal boot");
        assert_eq!(run.exit_code, KERNEL_SUCCESS_EXIT);
        assert_eq!(
            run.devices,
            [
                "-device",
                "qemu-xhci,addr=0x4",
                "-drive",
                "if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/nvme-1k.img",
                "-device",
                "nvme,serial=bismuth0,mdts=7,logical_block_size=1024,physical_block_size=1024,drive=nv0,addr=0x5",
            ]
        );
        assert_eq!(
            run.image.as_deref(),
            Some("target/boot-scenarios/nvme-1k.img")
        );
        assert_eq!(run.contents.unwrap()(), crate::gpt_image::image());
        let ordinary = &cases[0].lines;
        let at = super::line_starting(&cases[0], "BISMUTH KERNEL NVME NAMESPACE ").unwrap();
        let screen = super::line_starting(&cases[0], "BISMUTH KERNEL SCREEN ").unwrap();
        assert_eq!(run.lines[..at], ordinary[..at]);
        assert_eq!(run.lines[at - 1], super::NVME_IDENTIFY);
        let refusal = "BISMUTH KERNEL NVME NAMESPACE ERROR: 0000:00:05.0 its blocks are 1024 bytes, not 512 or 4096, which the kernel reads";
        let left = "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=0 kept=3; left enabled with its admin queues, no I/O queue";
        assert_eq!(run.lines[at..at + 2], [refusal, left]);
        assert_eq!(
            run.lines[at + 2],
            ordinary[screen].replace("inuse+12]", "inuse+9]")
        );
        assert_eq!(run.lines[at + 3..], ordinary[screen + 1..]);
        let mut check = Scenario::new("namespace", None, String::new(), 65);
        check.lines = run.lines[at..at + 2].to_vec();
        check.absent_prefixes = run.absent_prefixes;
        let good = format!("{refusal}\n{left}\n");
        assert_eq!(super::boot_failure(&check, Some(65), &good), None);
        for bad in [
            format!("{left}\n"),
            format!("{left}\n{refusal}\n"),
            good.replace("1024 bytes", "2048 bytes"),
            good.replace("reads=0", "reads=1"),
            good.replace("kept=3", "kept=6"),
            good.replace("no I/O queue", "I/O queue pair 1"),
            format!("{good}BISMUTH KERNEL NVME IO ERROR: failed\n"),
            format!("{good}BISMUTH KERNEL GPT ERROR: block-size\n"),
        ] {
            assert!(
                super::boot_failure(&check, Some(65), &bad).is_some(),
                "{bad}"
            );
        }
        for unexpected in &ordinary[at..screen - 1] {
            let bad = format!("{good}{unexpected}\n");
            assert!(
                super::boot_failure(&check, Some(65), &bad).is_some(),
                "{unexpected}"
            );
        }
    }

    #[test]
    fn nvme_cmb_refuses_after_reset_and_never_reports_a_disk_read() {
        let cases = pci_scenarios(&two_segment_kernel()).unwrap();
        let run = cases
            .iter()
            .find(|r| r.name == "nvme-cmb")
            .expect("missing CMB refusal boot");
        assert_eq!(
            run.devices,
            [
                "-device",
                "qemu-xhci,addr=0x4",
                "-drive",
                "if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/nvme-cmb.img",
                "-device",
                "nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,addr=0x5,cmb_size_mb=1",
            ]
        );
        assert_eq!(
            run.image.as_deref(),
            Some("target/boot-scenarios/nvme-cmb.img")
        );
        assert_eq!(run.contents.unwrap()(), crate::gpt_image::image());
        let ordinary = &cases[0].lines;
        assert_eq!(run.lines[..27], ordinary[..27]);
        assert_eq!(run.lines[27], format!("{} bar2=m64p:[hex]", ordinary[27]));
        assert_eq!(run.lines[28..34], ordinary[28..34]);
        assert_eq!(run.lines[35], ordinary[43].replace("inuse+12]", "inuse+9]"));
        assert_eq!(run.lines[36..], ordinary[44..]);
        let refusal = "BISMUTH KERNEL NVME ENABLE ERROR: 0000:00:05.0 it has a controller memory buffer a reset may leave enabled, so it is not brought up; left disabled, bus mastering off, as the reset left it";
        assert_eq!(run.lines[34], refusal);
        let mut check = Scenario::new("cmb", None, String::new(), 65);
        check.lines = run.lines[33..35].to_vec();
        check.absent_prefixes = run.absent_prefixes;
        let reset = "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 enabled=0 ready=0 fatal=0 waited=6us was-master=1 master=0 command=0x3";
        let good = format!("{reset}\n{refusal}\n");
        assert_eq!(super::boot_failure(&check, Some(65), &good), None);
        for bad in [
            format!("{refusal}\n"),
            format!("{reset}\n"),
            format!("{refusal}\n{reset}\n"),
        ] {
            assert!(super::boot_failure(&check, Some(65), &bad).is_some());
        }
        for unexpected in &ordinary[34..43] {
            assert!(
                super::boot_failure(&check, Some(65), &format!("{good}{unexpected}\n")).is_some(),
                "{unexpected}"
            );
        }
    }

    #[test]
    fn pci_middle_bus_keeps_the_nvme_address_after_walking_usb() {
        let cases = pci_scenarios(&two_segment_kernel()).unwrap();
        let run = cases
            .iter()
            .find(|case| case.name == "nvme-middle-bus")
            .expect("missing middle bus boot");
        assert_eq!(
            run.devices,
            [
                "-device",
                "pcie-root-port,id=rp1,chassis=1,addr=0x2",
                "-device",
                "pcie-root-port,id=rp2,chassis=2,addr=0x3",
                "-drive",
                "if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/nvme-middle-bus.img",
                "-device",
                "nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,bus=rp1,addr=0x0",
                "-device",
                "qemu-xhci,bus=rp2,addr=0x0"
            ]
        );
        assert_eq!(
            run.image.as_deref(),
            Some("target/boot-scenarios/nvme-middle-bus.img")
        );
        assert_eq!(run.contents.unwrap()(), crate::gpt_image::image());
        // Only the two ports replace the root-bus control's endpoints.
        assert_eq!(run.lines[24..26], cases[0].lines[24..26]);
        assert_eq!(run.lines[28..31], cases[0].lines[28..31]);
        assert!(run.lines[26].contains(" 0000:00:02.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 secondary=01 subordinate=01 "));
        assert!(run.lines[27].contains(" 0000:00:03.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 secondary=02 subordinate=02 "));
        assert!(
            run.lines[31].contains(" 0000:01:00.0 vendor=0x1b36 device=0x0010 class=0x010802 ")
        );
        assert!(
            run.lines[32].contains(" 0000:02:00.0 vendor=0x1b36 device=0x000d class=0x0c0330 ")
        );
        assert_eq!(
            run.lines[33],
            "BISMUTH KERNEL PCI WALK entries=1 buses=3 functions=9 skipped=0 hosts=0 frames=1 in-use=[=inuse+5] stack=[1..=32768]"
        );
        // The same storage evidence as the root-bus control, with the
        // controller on bus one and one extra table frame throughout.
        for (line, ordinary) in run.lines[34..45].iter().zip(&cases[0].lines[32..43]) {
            assert!(line.contains(" 0000:01:00.0 "));
            assert_eq!(
                *line,
                ordinary
                    .replace("0000:00:05.0", "0000:01:00.0")
                    .replace("inuse+4]", "inuse+5]")
                    .replace("inuse+7]", "inuse+8]")
                    .replace("inuse+10]", "inuse+11]")
            );
        }
        assert!(run.lines[44].contains(" reads=11 kept=6;"));
        assert!(run.lines[45].contains("at=0xffff808000307000 frames=2 in-use=[=inuse+13]"));
    }

    #[test]
    fn the_pci_scenarios_add_their_devices_and_expect_their_functions() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let all = pci_scenarios(&kernel).expect("scenarios");
        let names: Vec<_> = all.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "pci-devices",
                "pci-bridge",
                "pci-host-bridge",
                "nvme-middle-bus",
                "nvme-cmb",
                "nvme-1k"
            ]
        );
        let (devices, bridge, host) = (&all[0], &all[1], &all[2]);
        assert_eq!(
            devices.devices,
            [
                "-device",
                "qemu-xhci,addr=0x4",
                "-drive",
                "if=none,id=nv0,format=raw,file=target/boot-scenarios/pci-devices.img",
                "-device",
                "nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,addr=0x5",
            ]
        );
        assert_eq!(
            devices.image.as_deref(),
            Some("target/boot-scenarios/pci-devices.img")
        );
        assert!(bridge.image.is_none() && normal.devices.is_empty());
        // The same boot up to the walk, and to its end.
        for scenario in &all {
            assert_eq!(
                scenario.lines[..24],
                normal.lines[..24],
                "{}",
                scenario.name
            );
            assert_eq!(scenario.lines.last(), normal.lines.last());
            assert_eq!(scenario.exit_code, 65);
        }
        // The USB controller (class 0c, subclass 03, interface 30, xHCI) and
        // the NVMe controller (01, 08, 02) among the machine's own five.
        assert_eq!(devices.lines.len(), 45);
        assert!(
            devices.lines[26].contains(" 0000:00:04.0 vendor=0x1b36 device=0x000d class=0x0c0330 ")
        );
        assert!(
            devices.lines[27].contains(" 0000:00:05.0 vendor=0x1b36 device=0x0010 class=0x010802 ")
        );
        assert_eq!(
            devices.lines[31],
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=7 skipped=0 hosts=0 frames=0 \
             in-use=[=inuse+4] stack=[1..=32768]"
        );
        // The NVMe controller reached: its 16 KiB mapped from 0x103000,
        // after bus 0, in the first last-level table, so no frame; its
        // registers as the capture stored with the NVMe library has them.
        assert_eq!(
            devices.lines[32],
            "BISMUTH KERNEL NVME 0000:00:05.0 bar0=m64:[hex] size=0x4000 version=1.4.0 \
             entries=2048 contiguous=1 stride=4 timeout=7500ms pages=4096-65536 enabled=1 \
             ready=1 fatal=0 frames=0 in-use=[=inuse+4]"
        );
        // Then taken from the firmware: reset within its 7.5 s, bus
        // mastering off.
        assert_eq!(
            devices.lines[33],
            "BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 \
             enabled=0 ready=0 fatal=0 waited=[1..=7500000]us was-master=1 master=0 \
             command=0x3"
        );
        // Then brought up with the kernel's admin queues, three frames more
        // in use, and asked who it is.
        assert_eq!(
            devices.lines[34],
            "BISMUTH KERNEL NVME ENABLE 0000:00:05.0 msi=[none|0] msix=[none|0] asq=[hex] acq=[hex] \
             data=[hex] aqa=0xff003f command=0x407 cc=0x460001 ready=1 fatal=0 \
             waited=[1..=7500000]us in-use=[=inuse+7]"
        );
        assert_eq!(
            devices.lines[35],
            "BISMUTH KERNEL NVME IDENTIFY 0000:00:05.0 model=[str:40] \
             serial=\"bismuth0\" firmware=[str:8] replaced=0 namespaces=[1..=4294967295] \
             max-transfer=524288 \
             waited=[1..=7500000]us left=enabled"
        );
        // Then its first read: the namespace, the I/O queues with three
        // frames more, the table and its three partitions, and the state
        // left (`the_nvme_scenarios_read_a_partition_table_from_the_image_written`).
        assert_eq!(
            devices.lines[36..43],
            super::read_lines(10, super::Table::Primary)
        );
        // Then the screen 16 KiB further on, from 0x107000, in the same
        // tables as on the normal boot, with the driver's six frames in
        // use besides.
        assert_eq!(
            devices.lines[43],
            normal.lines[31]
                .replace("at=0xffff808000103000", "at=0xffff808000107000")
                .replace("in-use=[=inuse+6]", "in-use=[=inuse+12]")
        );
        // Behind the root port and the bridge behind it, buses 1 and 2, and
        // one more table frame, in use after the walk.
        assert_eq!(bridge.lines.len(), 36);
        assert!(bridge.lines[26].contains(" 0000:00:02.0 vendor=0x1b36 device=0x000c class=0x060400 header=0x01 secondary=01 subordinate=02 "));
        assert!(bridge.lines[30].contains(" 0000:01:00.0 vendor=0x1b36 device=0x000e class=0x060400 header=0x01 secondary=02 subordinate=02 "));
        assert!(
            bridge.lines[31].contains(" 0000:02:01.0 vendor=0x1b36 device=0x000d class=0x0c0330 ")
        );
        assert_eq!(
            bridge.lines[32],
            "BISMUTH KERNEL PCI WALK entries=1 buses=3 functions=8 skipped=0 hosts=0 frames=1 \
             in-use=[=inuse+5] stack=[1..=32768]"
        );
        // Then the screen, after three buses: from 0x303000, in the second
        // last-level table the walk made and two more, in use the walk's
        // frames and those two. No NVMe controller before it.
        assert_eq!(bridge.lines[33], NO_NVME);
        assert_eq!(
            bridge.lines[34],
            "BISMUTH KERNEL SCREEN width=[=width] height=[=height] format=bgr scale=1 \
             cells=160x50 fb=0x80000000 at=0xffff808000303000 frames=2 in-use=[=inuse+7] \
             replayed=[1..=4096] lost=0"
        );
        // The second host bridge in slot 9 and its line, among the machine's
        // own five; its buses not walked; an image of its own for its NVMe
        // controller.
        assert_eq!(
            host.devices,
            [
                "-device",
                "pxb-pcie,id=pxb1,bus_nr=0x80,bus=pcie.0,addr=0x9",
                "-device",
                "pcie-root-port,id=rpx,bus=pxb1,chassis=5",
                "-drive",
                "if=none,id=nv1,format=raw,file=target/boot-scenarios/pci-host-bridge.img",
                "-device",
                "nvme,serial=bismuth1,drive=nv1,bus=rpx",
            ]
        );
        assert_eq!(
            host.image.as_deref(),
            Some("target/boot-scenarios/pci-host-bridge.img")
        );
        assert_eq!(host.lines.len(), 35);
        assert_eq!(
            host.lines[26],
            "BISMUTH KERNEL PCI 0000:00:09.0 vendor=0x1b36 device=0x000b class=0x060000 \
             header=0x00"
        );
        assert_eq!(
            host.lines[27],
            "BISMUTH KERNEL PCI HOST 0000:00:09.0 is another host bridge; any buses it roots \
             are not walked"
        );
        assert_eq!(
            host.lines[31],
            "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=6 skipped=0 hosts=1 frames=0 \
             in-use=[=inuse+4] stack=[1..=32768]"
        );
        // Its NVMe controller is behind the buses not walked: none found.
        assert_eq!(host.lines[32], NO_NVME);
        assert_eq!(host.lines[33], normal.lines[31]);
    }

    #[test]
    fn the_function_lines_hold_identity_exactly_and_addresses_as_any() {
        // What the default machine printed, as another firmware build might
        // place its address registers: every address moved.
        let printed = [
            "0000:00:00.0 vendor=0x8086 device=0x29c0 class=0x060000 header=0x00",
            "0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 \
             bar0=m32p:0xc0000000 bar2=m32:0xc1011000",
            "0000:00:1f.0 vendor=0x8086 device=0x2918 class=0x060100 header=0x80",
            "0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 header=0x80 \
             bar4=io:0xc040 bar5=m32:0xc1010000",
            "0000:00:1f.3 vendor=0x8086 device=0x2930 class=0x0c0500 header=0x80 bar4=io:0xc000",
        ];
        for (expected, printed) in DEFAULT_FUNCTIONS.iter().zip(printed) {
            assert!(super::line_matches(expected, printed), "{printed}");
        }
        // But not another function, kind of register or set of registers.
        for (at, wrong) in [
            (
                0,
                "0000:00:00.0 vendor=0x8086 device=0x29c1 class=0x060000 header=0x00",
            ),
            (
                0,
                "0000:00:00.0 vendor=0x8086 device=0x29c0 class=0x060000 header=0x80",
            ),
            (
                1,
                "0000:00:02.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 \
                 bar0=m32p:0x80000000 bar2=m32:0x81011000",
            ),
            (
                1,
                "0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 \
                 bar0=m32:0x80000000 bar2=m32:0x81011000",
            ),
            (
                1,
                "0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 \
                 bar0=m32p:0x80000000 bar2=m64:0x81011000",
            ),
            (
                1,
                "0000:00:01.0 vendor=0x1234 device=0x1111 class=0x030000 header=0x00 \
                 bar0=m32p:0x80000000",
            ),
            (
                3,
                "0000:00:1f.2 vendor=0x8086 device=0x2922 class=0x010601 header=0x80 \
                 bar4=m32:0x6040 bar5=m32:0x81010000",
            ),
            (
                4,
                "0000:00:1f.3 vendor=0x8086 device=0x2930 class=0x0c0500 header=0x80 \
                 bar4=io:0x6000 bar5=io:0x7000",
            ),
        ] {
            assert!(
                !super::line_matches(DEFAULT_FUNCTIONS[at], wrong),
                "{wrong}"
            );
        }
    }

    #[test]
    fn the_screen_scenarios_capture_after_their_last_line() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let screen = screen_scenario(&kernel).expect("scenario");
        assert_eq!(screen.capture, Some(KERNEL_MARKER));
        assert_eq!(screen.exit_code, 0);
        assert_eq!(screen.lines, normal.lines);
        let fault = &DELIBERATE_FAULTS[1];
        let shown = screen_fault_scenario(fault, &kernel).expect("scenario");
        assert_eq!(shown.name, "screen-fault");
        assert_eq!(shown.capture, Some(FAULT_MARKER));
        assert_eq!(shown.exit_code, 0);
        let plain = fault_scenario(fault, &kernel).expect("scenario");
        assert_eq!(shown.lines, plain.lines);
        assert_eq!(shown.fault.map(|f| f.start), plain.fault.map(|f| f.start));
        // The scrolling one: the normal lines with forty scroll lines
        // just before the last.
        let scrolling = screen_scroll_scenario(&kernel).expect("scenario");
        assert_eq!(scrolling.name, "screen-scroll");
        assert_eq!(scrolling.capture, Some(KERNEL_MARKER));
        assert_eq!(scrolling.exit_code, 0);
        let count = normal.lines.len();
        assert_eq!(scrolling.lines.len(), count + 40);
        assert_eq!(scrolling.lines[..count - 1], normal.lines[..count - 1]);
        assert_eq!(scrolling.lines.last(), normal.lines.last());
        assert!(scrolling.lines[count - 1].starts_with("BISMUTH KERNEL SCROLL line=1 bcd"));
        let final_scroll = &scrolling.lines[count + 38];
        assert!(final_scroll.starts_with("BISMUTH KERNEL SCROLL line=40 "));
        assert_eq!(final_scroll.len(), 545);
        assert_eq!(
            final_scroll.get(512..),
            Some("cdefghijklmnopqrstuvwxyzabcdefghi")
        );
    }

    #[test]
    fn the_walks_line_holds_its_frames_to_the_frames_line() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let bridge = &pci_scenarios(&kernel).expect("scenarios")[1];
        // What 256 MiB boots printed: the boot stage's usable pages, the
        // frames line and the walk's.
        let left = "BISMUTH FIRMWARE LEFT descriptors=103 usable=52561 bs=0";
        let frames = "BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52401 free=52396 \
                      in-use=5 bitmap=0x0000000000100000";
        let walk = "BISMUTH KERNEL PCI WALK entries=1 buses=1 functions=5 skipped=0 hosts=0 \
                    frames=0 in-use=9 stack=15448";
        let seen = |expected: &Scenario, walk: &str| {
            let printed = format!("{left}\n{frames}\n{walk}\n");
            let lines = [
                "BISMUTH FIRMWARE LEFT ",
                "BISMUTH KERNEL FRAMES ",
                "BISMUTH KERNEL PCI WALK ",
            ]
            .map(|start| {
                let at = super::line_starting(expected, start).expect("expected");
                expected.lines[at].clone()
            });
            super::seen_lines(&lines, &printed).is_ok()
        };
        assert!(seen(normal, walk));
        for wrong in [
            walk.replace("in-use=9", "in-use=10"),
            walk.replace("in-use=9", "in-use=5"),
            walk.replace("functions=5", "functions=6"),
            walk.replace("buses=1", "buses=2"),
            walk.replace("frames=0", "frames=1"),
            walk.replace("skipped=0", "skipped=1"),
            walk.replace("hosts=0", "hosts=1"),
            walk.replace("stack=15448", "stack=32769"),
            walk.replace("stack=15448", "stack=0"),
        ] {
            assert!(!seen(normal, &wrong), "{wrong}");
        }
        let bridged = "BISMUTH KERNEL PCI WALK entries=1 buses=3 functions=8 skipped=0 hosts=0 \
                       frames=1 in-use=10 stack=15448";
        assert!(seen(bridge, bridged));
        assert!(!seen(bridge, &bridged.replace("in-use=10", "in-use=9")));
    }

    #[test]
    fn the_screen_follows_what_the_device_area_mapped_before_it() {
        use super::{
            DEVICE_BASE, PCI_BUS_BYTES, QEMU_FRAME_BUFFER_SIZE, REGISTER_PAGE,
            device_area_before_screen, kernel_pci, kernel_screen,
        };
        // The constants are the kernel's.
        assert_eq!(PCI_BUS_BYTES, kernel_pci::BUS_BYTES);
        assert_eq!(DEVICE_BASE, super::kernel_space::DEVICE_BASE);
        // The walk's frames each scenario expects are what its buses take
        // one after another after the controllers' three pages, by the
        // walk's own count: none for bus 0, one for buses 1 and 2.
        let walked = |buses: u64| -> u64 {
            (0..buses)
                .map(|bus| {
                    let at = DEVICE_BASE + 3 * REGISTER_PAGE + bus * PCI_BUS_BYTES;
                    kernel_pci::table_frames(at, PCI_BUS_BYTES)
                })
                .sum()
        };
        assert_eq!(walked(1), 0);
        assert_eq!(walked(3), 1);
        // Where the screen goes, and what it takes, by the screen's count
        // and by the walk's, which agree: the default machine, without an
        // HPET, and behind the bridge.
        for (hpet, buses, at, frames) in [
            (true, 1, 0x10_3000, 2),
            (false, 1, 0x10_2000, 2),
            (true, 3, 0x30_3000, 2),
        ] {
            let before = device_area_before_screen(hpet, buses);
            assert_eq!(before, at);
            let start = DEVICE_BASE + before;
            assert_eq!(
                kernel_screen::table_frames(DEVICE_BASE, start, QEMU_FRAME_BUFFER_SIZE),
                frames
            );
            assert_eq!(
                kernel_pci::table_frames(start, QEMU_FRAME_BUFFER_SIZE),
                frames
            );
        }
        // Printed by the merged kernel: the bridge's screen line, held to
        // its frames line through the walk's frame and its own two.
        let kernel = two_segment_kernel();
        let bridge = &pci_scenarios(&kernel).expect("scenarios")[1];
        let expected = [
            "BISMUTH DISPLAY ",
            "BISMUTH FIRMWARE LEFT ",
            "BISMUTH KERNEL FRAMES ",
            "BISMUTH KERNEL SCREEN ",
        ]
        .map(|start| {
            let at = super::line_starting(bridge, start).expect("expected");
            bridge.lines[at].clone()
        });
        let display = "BISMUTH DISPLAY mode=0 of 30 width=1280 height=800 format=1 per-line=1280 \
                       masks=0x0,0x0,0x0,0x0 base=0x80000000 size=4096000";
        let left = "BISMUTH FIRMWARE LEFT descriptors=103 usable=52472 bs=0";
        let frames = "BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52312 free=52307 \
                      in-use=5 bitmap=0x0000000000100000";
        let screen = "BISMUTH KERNEL SCREEN width=1280 height=800 format=bgr scale=1 cells=160x50 \
                      fb=0x80000000 at=0xffff808000303000 frames=2 in-use=12 replayed=SEEN lost=0";
        let seen = |screen: &str| {
            let printed = format!("{display}\n{left}\n{frames}\n{screen}\n");
            super::seen_lines(&expected, &printed).is_ok()
        };
        let screen = screen.replace("SEEN", "2348");
        assert!(seen(&screen));
        for wrong in [
            screen.replace("at=0xffff808000303000", "at=0xffff808000103000"),
            screen.replace("frames=2", "frames=1"),
            screen.replace("in-use=12", "in-use=11"),
            screen.replace("in-use=12", "in-use=13"),
        ] {
            assert!(!seen(&wrong), "{wrong}");
        }
    }

    #[test]
    fn the_rendered_text_is_cut_where_the_kernel_cuts_its_early_text() {
        use super::{as_drawn, kernel_screen::EARLY_BYTES};
        let screen = "BISMUTH KERNEL SCREEN width=1280 lost=0\nBISMUTH KERNEL OK\n";
        // All of it kept: drawn as printed.
        let short = format!("BISMUTH KERNEL TABLES OK\n{screen}");
        assert_eq!(as_drawn(&short), short);
        // More than the buffer holds: its first bytes, cut inside a line,
        // so a newline, then the screen's line and the rest as printed.
        let early = format!("{}\n", "x".repeat(99)).repeat(EARLY_BYTES / 100 + 2);
        assert_ne!(EARLY_BYTES % 100, 0);
        assert_eq!(
            as_drawn(&format!("{early}{screen}")),
            format!("{}\n{screen}", &early[..EARLY_BYTES])
        );
        // Cut at a line's end: no newline added.
        let whole = format!("{}\n", "y".repeat(EARLY_BYTES - 1)).repeat(2);
        assert_eq!(
            as_drawn(&format!("{whole}{screen}")),
            format!("{}{screen}", &whole[..EARLY_BYTES])
        );
        // No screen line, as without a display: drawn nowhere, kept as is.
        let none = "BISMUTH KERNEL TABLES OK\nBISMUTH KERNEL OK\n";
        assert_eq!(as_drawn(none), none);
    }

    #[test]
    fn early_replay_uses_the_room_left_after_a_character_does_not_fit() {
        use super::{
            as_drawn,
            kernel_screen::{EARLY_BYTES, LINE_BYTES},
        };
        let prefix = format!("{}\n", "a".repeat(EARLY_BYTES - 3));
        let screen = "BISMUTH KERNEL SCREEN width=1280\n";
        // Two bytes remain. The emoji does not fit, but the next line does.
        assert_eq!(
            as_drawn(&format!("{prefix}\u{1f600}\nX\n{screen}")),
            format!("{prefix}X\n{screen}")
        );
        // A full line-buffer chunk also hands its bytes over before the
        // newline. The same two bytes are available for the next chunk.
        let chunk = format!("\u{1f600}{}", "b".repeat(LINE_BYTES - 4));
        assert_eq!(
            as_drawn(&format!("{prefix}{chunk}X\n{screen}")),
            format!("{prefix}X\n{screen}")
        );
        // Two ASCII bytes fill the buffer; replay then ends the cut row.
        assert_eq!(
            as_drawn(&format!("{prefix}AB\nX\n{screen}")),
            format!("{prefix}AB\n{screen}")
        );
    }

    #[test]
    fn the_frames_lines_hold_the_kernels_counts_to_the_boot_stages() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let expected = [7, 14, 15, 16, 17].map(|at| normal.lines[at].clone());
        // What a 256 MiB boot printed.
        let left = "BISMUTH FIRMWARE LEFT descriptors=103 usable=52607 bs=0";
        let frames = "BISMUTH KERNEL FRAMES covered=64838 held=160 usable=52447 free=52442 \
                      in-use=5 bitmap=0x0000000000100000";
        let space = "BISMUTH KERNEL ADDRESS SPACE root=0x105000 dropped=2 checked=35 frames=1";
        let device = "BISMUTH KERNEL DEVICE lapic=0xfee00000 at=0xffff808000000000 \
                      register=0x50014 version=0x14 entries=6 pat=0x7040600070406 frames=3 \
                      in-use=9";
        let leak = "BISMUTH KERNEL LEAK TEST frames=2048 before=52438 during=50390 after=52438 \
                    in-use=9 recount=52438";
        let seen = |frames: &str, space: &str, device: &str, leak: &str| {
            let printed = format!("{left}\n{frames}\n{space}\n{device}\n{leak}\n");
            super::seen_lines(&expected, &printed).is_ok()
        };
        let passes = |frames: &str, leak: &str| seen(frames, space, device, leak);
        assert!(passes(frames, leak));
        // Isolate the capacity check: keep a valid bitmap address and make
        // every downstream count agree for each synthetic held count.
        for (held, accepted) in [(0, false), (1, true), (256, true), (257, false)] {
            let usable = 52607 - held;
            let free = usable - 5;
            let before = free - 4;
            let during = before - 2048;
            let frames = format!(
                "BISMUTH KERNEL FRAMES covered=64838 held={held} usable={usable} free={free} \
                 in-use=5 bitmap=0x0000000000100000"
            );
            let leak = format!(
                "BISMUTH KERNEL LEAK TEST frames=2048 before={before} during={during} \
                 after={before} in-use=9 recount={before}"
            );
            assert_eq!(passes(&frames, &leak), accepted, "{frames}");
        }
        // If the tracker took all low memory, the counts could still agree
        // across every line, including the larger bitmap and its users.
        let no_holdback = "BISMUTH KERNEL FRAMES covered=65094 held=0 usable=52607 free=52601 \
                           in-use=6 bitmap=0x0000000000000000";
        let no_holdback_leak = "BISMUTH KERNEL LEAK TEST frames=2048 before=52597 during=50549 \
                                after=52597 in-use=10 recount=52597";
        let matches_without_holdback = |frames: &str| {
            seen(
                frames,
                &space.replace("0x105000", "0x6000"),
                &device.replace("in-use=9", "in-use=10"),
                no_holdback_leak,
            )
        };
        assert!(
            !matches_without_holdback(no_holdback),
            "accepted no holdback"
        );
        // Isolate the held count by giving that same transcript a high bitmap.
        assert!(!matches_without_holdback(
            &no_holdback.replace("0x0000000000000000", "0x0000000000100000")
        ));
        // Conversely, keep the correct counts and move only the bitmap.
        assert!(!passes(
            &frames.replace("0x0000000000100000", "0x00000000000fffff"),
            leak
        ));
        assert!(passes(
            &frames.replace("0x0000000000100000", "0x0000000000101000"),
            leak
        ));
        // The switch's and the device mapping's frames not counted, or one
        // too many, and the lines in the wrong order.
        for (space, device) in [
            (space.replace("frames=1", "frames=2"), device.to_string()),
            (
                space.replace("checked=35", "checked=34"),
                device.to_string(),
            ),
            (space.replace("dropped=2", "dropped=0"), device.to_string()),
            (
                space.replace("dropped=2", "dropped=257"),
                device.to_string(),
            ),
            (space.to_string(), device.replace("frames=3", "frames=4")),
            (space.to_string(), device.replace("in-use=9", "in-use=5")),
            (space.to_string(), device.replace("in-use=9", "in-use=10")),
            (
                space.to_string(),
                device.replace("lapic=0xfee00000", "lapic=0xfec00000"),
            ),
            (
                space.to_string(),
                device.replace("at=0xffff808000000000", "at=0xffff808000001000"),
            ),
            (
                space.to_string(),
                device.replace("pat=0x7040600070406", "pat=0x7040601070406"),
            ),
            (
                space.to_string(),
                device.replace("register=0x50014", "register=0x50015"),
            ),
        ] {
            assert!(!seen(frames, &space, &device, leak), "{space} {device}");
        }
        assert!(!seen(frames, device, space, leak));
        // The leak test's counts without the table frames.
        let untied = "BISMUTH KERNEL LEAK TEST frames=2048 before=52442 during=50394 after=52442 \
                      in-use=5 recount=52442";
        assert!(!passes(frames, untied));
        let wrong_frames = [
            // The held-back pages not taken off, or taken off twice.
            frames.replace("usable=52447", "usable=52607"),
            frames.replace("usable=52447", "usable=52287"),
            frames.replace("held=160", "held=0"),
            frames.replace("held=160", "held=159"),
            frames.replace("held=160", "held=257"),
            frames.replace("in-use=5", "in-use=0"),
            frames.replace("in-use=5", "in-use=7"),
            frames.replace("covered=64838", "covered=65537"),
            frames.replace(" bitmap=0x0000000000100000", ""),
        ];
        for frames in &wrong_frames {
            assert!(!passes(frames, leak), "{frames}");
        }
        let wrong_leak = [
            leak.replace("after=52438", "after=52437"),
            leak.replace("during=50390", "during=50391"),
            leak.replace("before=52438", "before=52439"),
            leak.replace("recount=52438", "recount=52437"),
            leak.replace("in-use=9", "in-use=10"),
            leak.replace("frames=2048", "frames=1"),
        ];
        for leak in &wrong_leak {
            assert!(!passes(frames, leak), "{leak}");
        }
    }

    #[test]
    fn the_no_room_scenario_expects_the_frames_error_after_the_acpi_line() {
        let kernel = two_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let scenario = no_room_scenario(&kernel).expect("scenario");
        assert_eq!(scenario.name, "frames-no-room");
        assert_eq!(scenario.memory, "256M");
        assert_eq!(scenario.exit_code, 67);
        assert_eq!(scenario.absent, ["BISMUTH KERNEL OK"]);
        assert_eq!(scenario.lines.len(), 15);
        assert_eq!(scenario.lines[..14], normal.lines[..14]);
        let line = &scenario.lines[14];
        assert!(super::line_matches(
            line,
            "BISMUTH KERNEL FRAMES ERROR: no usable range holds the copy of the regions and \
             the bitmap, pages: 5"
        ));
        assert!(!super::line_matches(
            line,
            "BISMUTH KERNEL FRAMES ERROR: no usable range holds the copy of the regions and \
             the bitmap, pages: 7"
        ));
    }

    #[test]
    fn hex_in_an_expected_line_matches_only_a_hexadecimal_number() {
        let expected = "AT [hex] END";
        let bounded = "AT [hex>=ff] END";
        for (printed, passes) in [
            ("AT 0xfe END", false),
            ("AT 0xff END", true),
            ("AT 0x100 END", true),
            ("AT 0xffffffffffffffff END", true),
            ("AT 0x10000000000000000 END", false),
            ("AT 0x END", false),
        ] {
            assert_eq!(
                super::line_matches_named(bounded, printed, &mut Vec::new()),
                passes,
                "{printed}"
            );
        }
        assert!(!super::line_matches_named(
            "AT [hex>=bogus] END",
            "AT 0xff END",
            &mut Vec::new()
        ));
        for (printed, passes) in [
            ("AT 0x0 END", true),
            ("AT 0xf778000 END", true),
            ("AT 0xffffffffffffffff END", true),
            ("AT 0x END", false),
            ("AT f778000 END", false),
            ("AT 0xF778000 END", false),
            ("AT 0xf778000g END", false),
            ("AT 0xf778000 ENDS", false),
            ("AT [hex] END", false),
        ] {
            assert_eq!(super::line_matches(expected, printed), passes, "{printed}");
        }
        // It mixes with ranges and names.
        let mixed = "T at=[hex] n=[n:1..=9]";
        assert!(super::line_matches(mixed, "T at=0x1f n=3"));
        assert!(!super::line_matches(mixed, "T at=0x1f n=10"));
    }

    #[test]
    fn the_stale_frames_scenario_is_pci_devices_with_its_line_and_disk() {
        let kernel = two_segment_kernel();
        let devices = pci_scenarios(&kernel).expect("scenarios").remove(0);
        let stale = super::stale_frames_scenario(&kernel).expect("scenario");
        assert_eq!(stale.name, "nvme-stale-frames");
        assert_eq!(
            stale.image.as_deref(),
            Some("target/boot-scenarios/nvme-stale-frames.img")
        );
        assert!(
            stale.devices.contains(
                &"if=none,id=nv0,format=raw,file=target/boot-scenarios/nvme-stale-frames.img"
                    .to_string()
            )
        );
        assert_eq!(stale.devices.len(), devices.devices.len());
        // Only the two fixture lines differ from the ordinary boot.
        let at = stale
            .lines
            .iter()
            .position(|line| line == "BISMUTH KERNEL NVME STALE frames=3")
            .expect("the stale line");
        assert!(stale.lines[at + 1].starts_with("BISMUTH KERNEL NVME ENABLE "));
        let mut without = stale.lines.clone();
        without.remove(at);
        let io = without
            .iter()
            .position(|line| line == "BISMUTH KERNEL NVME STALE IO filled=3 zero=3")
            .expect("the I/O frame check");
        assert!(without[io - 1].starts_with("BISMUTH KERNEL NVME IDENTIFY "));
        assert!(without[io + 1].starts_with("BISMUTH KERNEL NVME NAMESPACE "));
        without.remove(io);
        assert_eq!(without, devices.lines);
        assert_eq!(stale.exit_code, devices.exit_code);
    }
    #[test]
    fn nvme_4k_boot_uses_the_independent_sfdisk_layout() {
        let kernel = two_segment_kernel();
        let case = super::table_scenarios(&kernel)
            .unwrap()
            .into_iter()
            .find(|s| s.name == "nvme-4k")
            .expect("4 KiB boot");
        assert_eq!(case.exit_code, KERNEL_SUCCESS_EXIT);
        assert_eq!(
            case.image.as_deref(),
            Some("target/boot-scenarios/nvme-4k.img")
        );
        assert!(
            case.devices.contains(
                &"if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/nvme-4k.img"
                    .to_string()
            )
        );
        assert!(case.devices.contains(&"nvme,serial=bismuth0,mdts=7,logical_block_size=4096,physical_block_size=4096,drive=nv0,addr=0x5".to_string()));
        let disk = (case.contents.unwrap())();
        assert_eq!(disk.len(), 1 << 20);
        // CRC-32 of the independently reconstructed raw image.
        assert_eq!(bismuth_gpt::crc32(&disk), 0x2E5DBA4A);
        assert_eq!(&disk[4096..4104], b"EFI PART");
        assert_eq!(&disk[255 * 4096..255 * 4096 + 8], b"EFI PART");
        let at = super::line_starting(&case, "BISMUTH KERNEL NVME NAMESPACE ").unwrap();
        let lines = &case.lines[at..at + 6];
        assert!(lines[0].ends_with(" blocks=256 capacity=[1..=256] block=4096"));
        assert!(lines[1].starts_with("BISMUTH KERNEL NVME IO "));
        assert_eq!(
            lines[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective disk=6C2E4F8B-AD30-4F72-9B1C-2D3E4F506172 entries=128 used=2 primary=ok backup=ok"
        );
        assert_eq!(
            lines[3],
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=0 type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B first=6 last=69 name=\"EFI system\""
        );
        assert_eq!(
            lines[4],
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=1 type=0FC63DAF-8483-4772-8E79-3D69D8477DE4 first=70 last=219 name=\"Bismuth data\""
        );
        assert!(lines[5].contains(" reads=11 kept=6;"));
    }

    #[test]
    fn the_nvme_scenarios_read_a_partition_table_from_the_image_written() {
        let kernel = two_segment_kernel();
        let devices = pci_scenarios(&kernel).expect("scenarios").remove(0);
        let written = (devices.contents.expect("contents"))();
        assert_eq!(written, crate::gpt_image::image());
        let at = devices
            .lines
            .iter()
            .position(|line| line.starts_with("BISMUTH KERNEL NVME IDENTIFY "))
            .expect("identify");
        let read = &devices.lines[at + 1..at + 8];
        assert!(read[0].starts_with("BISMUTH KERNEL NVME NAMESPACE 0000:00:05.0 "));
        assert!(read[0].ends_with(" blocks=2048 capacity=[1..=2048] block=512"));
        assert!(read[1].starts_with("BISMUTH KERNEL NVME IO 0000:00:05.0 "));
        assert!(read[1].contains(" entries=64,256 in-use=[=inuse+"));
        assert_eq!(
            read[2],
            "BISMUTH KERNEL GPT 0000:00:05.0 copy=primary mbr=protective \
             disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 primary=ok backup=ok"
        );
        assert_eq!(
            read[5],
            "BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=3 \
             type=B15A7002-0002-4000-8000-4249534D5554 first=1536 last=1983 \
             name=\"?n?code ?3?\""
        );
        assert_eq!(
            read[6],
            "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=11 kept=6; left enabled with its admin \
             queues and I/O queue pair 1, nothing outstanding"
        );
        assert!(devices.lines[at + 8].starts_with("BISMUTH KERNEL SCREEN "));
        // The controller is given its blocks' size on the command line.
        assert!(devices.devices.contains(
            &"nvme,serial=bismuth0,mdts=7,logical_block_size=512,drive=nv0,addr=0x5".to_string()
        ));
        // The backup used when the primary header's checksum is wrong, and
        // a blank disk.
        let [backup, blank, _] = super::table_scenarios(&kernel).expect("scenarios");
        assert_eq!(backup.name, "nvme-gpt-backup");
        assert_eq!(
            (backup.contents.expect("contents"))(),
            crate::gpt_image::image_with_bad_primary()
        );
        assert!(
            backup.lines.contains(
                &"BISMUTH KERNEL GPT 0000:00:05.0 copy=backup mbr=protective \
              disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 \
              primary=header-checksum backup=ok"
                    .to_string()
            )
        );
        assert!(backup.lines.iter().any(
            |line| line.starts_with("BISMUTH KERNEL NVME LEFT ") && line.contains(" reads=7 ")
        ));
        assert_eq!(blank.name, "nvme-no-table");
        assert_eq!((blank.contents.expect("contents"))(), vec![0u8; 1 << 20]);
        assert!(
            blank
                .lines
                .contains(&"BISMUTH KERNEL GPT 0000:00:05.0 none: block 0 is blank".to_string())
        );
        assert!(
            !blank
                .lines
                .iter()
                .any(|line| line.starts_with("BISMUTH KERNEL GPT PARTITION"))
        );
        for scenario in [&backup, &blank] {
            assert!(scenario.devices.contains(&format!(
                "if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/{}.img",
                scenario.name
            )));
            assert_eq!(
                scenario.image.as_deref(),
                Some(format!("target/boot-scenarios/{}.img", scenario.name).as_str())
            );
        }
    }

    #[test]
    fn file_image_requires_two_good_gpt_headers_before_reading_the_volume() {
        let runs = super::file_image::scenarios(&two_segment_kernel()).unwrap();
        let sound = runs.iter().find(|r| r.name == "nvme-file").unwrap();
        let good = sound.contents.unwrap()();
        let table = super::line_starting(sound, "BISMUTH KERNEL GPT ").unwrap();
        for (name, byte, copy, health) in [
            (
                "nvme-file-bad-primary",
                528,
                "backup",
                "primary=header-checksum backup=ok",
            ),
            (
                "nvme-file-bad-backup",
                1_048_080,
                "primary",
                "primary=ok backup=header-checksum",
            ),
        ] {
            let run = runs
                .iter()
                .find(|r| r.name == name)
                .expect("damaged header boot");
            let mut expected = good.clone();
            expected[byte] ^= 1;
            assert!(
                run.contents.unwrap()() == expected,
                "{name} changed other disk bytes"
            );
            let path = format!("target/boot-scenarios/{name}.img");
            assert_eq!(run.image.as_ref(), Some(&path));
            let drive = format!("if=none,id=nv0,format=raw,readonly=on,file={path}");
            assert!(run.devices.windows(2).any(|p| p == ["-drive", &drive]));
            assert_eq!(run.exit_code, KERNEL_SUCCESS_EXIT);
            assert_eq!(
                run.lines[table],
                format!(
                    "BISMUTH KERNEL GPT 0000:00:05.0 copy={copy} mbr=protective disk=B15A0001-2026-4E93-9A51-001122334455 entries=128 used=3 {health}"
                )
            );
            assert_eq!(
                run.lines[table + 1..table + 4],
                sound.lines[table + 1..table + 4]
            );
            assert_eq!(
                run.lines[table + 4],
                "BISMUTH KERNEL FILE ERROR: unsupported test volume"
            );
            assert_eq!(
                run.lines[table + 5],
                "BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=7 kept=6; left enabled with its admin queues and I/O queue pair 1, nothing outstanding"
            );
            assert!(
                run.absent_prefixes
                    .contains(&"BISMUTH KERNEL FILE partition=")
            );
        }
    }

    #[test]
    fn runner_checks_read_only_images_after_boot() {
        use std::fs;
        struct Images(std::path::PathBuf);
        impl Drop for Images {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "bismuth-runner-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let images = Images(dir);
        let kernel = two_segment_kernel();
        let cases = || {
            super::file_image::scenarios(&kernel)
                .unwrap()
                .into_iter()
                .chain([
                    super::file_image::console(&kernel).unwrap(),
                    super::nvme_middle_bus(&kernel).unwrap(),
                    super::nvme_cmb(&kernel).unwrap(),
                    super::nvme_1k(&kernel).unwrap(),
                ])
        };
        #[derive(Clone, Copy)]
        enum Disk {
            Clean,
            Changed,
            Removed,
        }
        // The second boot stops the loop before it can consult the stack snapshot.
        let check = |mut case: Scenario, disk: Disk, serial: &str| {
            let name = case.name;
            let path = images.0.join(name);
            if case.image.is_some() {
                case.image = Some(path.to_str().unwrap().to_owned());
            }
            case.lines = vec!["booted".into()];
            let stop = Scenario::new("stop", None, String::new(), 65);
            let mut visited = Vec::new();
            let error = super::run_scenarios(vec![case, stop], false, |run| {
                visited.push(run.name);
                if run.name == "stop" {
                    return Err("next boot".into());
                }
                if let Some(make) = run.contents {
                    let mut bytes = make();
                    fs::write(&path, &bytes).unwrap();
                    match disk {
                        Disk::Clean => {}
                        Disk::Changed => {
                            bytes[587 * 512] ^= 1;
                            fs::write(&path, bytes).unwrap();
                        }
                        Disk::Removed => fs::remove_file(&path).unwrap(),
                    }
                }
                Ok(super::Booted {
                    status: Some(run.exit_code),
                    serial: serial.into(),
                    picture: None,
                })
            })
            .unwrap_err();
            let expected = if error == "next boot" {
                vec![name, "stop"]
            } else {
                vec![name]
            };
            assert_eq!(visited, expected, "{name}: {error}");
            error
        };
        for case in cases() {
            assert_eq!(check(case, Disk::Clean, "booted\n"), "next boot");
        }
        // A changed disk takes precedence even when the serial check would fail.
        for serial in ["booted\n", ""] {
            for case in cases() {
                let path = images.0.join(case.name);
                assert_eq!(
                    check(case, Disk::Changed, serial),
                    format!("read-only test disk changed: {}", path.display())
                );
            }
        }
        let first = || cases().next().unwrap();
        let lost = images.0.join("nvme-file");
        assert!(
            check(first(), Disk::Removed, "booted\n")
                .starts_with(&format!("could not check {}: ", lost.display()))
        );
        let mut missing = first();
        missing.image = None;
        assert_eq!(
            check(missing, Disk::Clean, "booted\n"),
            "missing read-only test disk"
        );
        let mut missing = first();
        missing.contents = None;
        assert_eq!(
            check(missing, Disk::Clean, "booted\n"),
            "missing read-only test contents"
        );
        let mut other = first();
        other.name = "nvme-file-unrelated";
        assert_eq!(check(other, Disk::Changed, ""), "next boot");
    }

    #[test]
    fn file_image_error_requires_the_data_stage_and_a_second_reset() {
        let cases = super::file_image::scenarios(&two_segment_kernel()).unwrap();
        let run = cases
            .iter()
            .find(|r| r.name == "nvme-file-error")
            .expect("mandatory file error boot");
        assert_eq!(run.contents.unwrap()(), cases[0].contents.unwrap()());
        assert_eq!(run.exit_code, 65);
        assert_eq!(
            run.image.as_deref(),
            Some("target/boot-scenarios/nvme-file-error.img")
        );
        assert!(run.devices.windows(2).any(|pair| pair == ["-blockdev", r#"{"driver":"blkdebug","node-name":"nv0","read-only":true,"image":{"driver":"file","filename":"target/boot-scenarios/nvme-file-error.img","read-only":true},"inject-error":[{"event":"none","iotype":"read","sector":587,"once":false}]}"#]));
        let left = super::line_starting(run, "BISMUTH KERNEL NVME LEFT ").unwrap();
        assert!(
            run.lines[left - 5].starts_with("BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=3 ")
        );
        let mut check = Scenario::new("error", None, run.lines[left - 1].clone(), 65);
        check.lines = run.lines[left - 1..=left + 1].to_vec();
        check.absent_prefixes = run.absent_prefixes;
        let good = "BISMUTH KERNEL FILE ERROR: test disk read failed\n\
                    BISMUTH KERNEL NVME LEFT 0000:00:05.0 reads=15 kept=6; reset again in 6us, bus mastering turned off: command=0x403\n\
                    BISMUTH KERNEL NVME RESET 0000:00:05.0 was-enabled=1 was-ready=1 wrote=1 enabled=0 ready=0 fatal=0 waited=6us was-master=1 master=0 command=0x403\n";
        assert_eq!(crate::boot_failure(&check, Some(65), good), None);
        for bad in [
            good.replace("reads=15", "reads=14"),
            good.replace("waited=6", "waited=7"),
            good.replace("master=0", "master=1"),
            good.replace("enabled=0", "enabled=1"),
            good.replace("ready=0", "ready=1"),
            good.split("BISMUTH KERNEL NVME RESET")
                .next()
                .unwrap()
                .to_string(),
            format!("{good}BISMUTH KERNEL FILE partition=1 name=HELLO.TXT\n"),
        ] {
            assert!(
                crate::boot_failure(&check, Some(65), &bad).is_some(),
                "{bad}"
            );
        }
    }
    #[test]
    fn console_boot_requires_one_complete_prompt_for_each_command() {
        use super::file_image::{COMMANDS, READY, prompted};
        assert_eq!(
            COMMANDS.as_slice(),
            [
                b"ls\n".as_slice(),
                b"cat ../BAD\n",
                b"cat EXTRA.BIN\n",
                b"cat STALE.TXT\n",
                b"cat HELLO.TXT\n",
                b"cat LONG.TXT\n",
                b"exit\n"
            ]
        );
        for raw in [
            READY.to_owned(),
            format!("{READY}\r"),
            format!("quoted {READY}\n"),
            format!("{READY}!\n"),
        ] {
            assert!(!prompted(raw.as_bytes(), 0));
        }
        let mut bytes = b"boot\n".to_vec();
        for sent in 0..COMMANDS.len() {
            bytes.extend_from_slice(READY.as_bytes());
            assert!(!prompted(&bytes, sent));
            bytes.extend_from_slice(if sent % 2 == 0 { b"\r\n" } else { b"\n" });
            assert!(prompted(&bytes, sent));
            assert!(!prompted(&bytes, sent + 1));
        }
    }

    #[test]
    fn console_boot_checks_rejection_before_file_and_no_automatic_output() {
        let kernel = two_segment_kernel();
        let mut run = super::file_image::console(&kernel).unwrap();
        assert_eq!(run.name, "nvme-file-console");
        assert_eq!(
            run.image.as_deref(),
            Some("target/boot-scenarios/nvme-file-console.img")
        );
        assert!(run.devices.windows(2).any(|p| p==["-drive","if=none,id=nv0,format=raw,readonly=on,file=target/boot-scenarios/nvme-file-console.img"]));
        let disk = run.contents.unwrap()();
        let root = &disk[583 * 512..584 * 512];
        assert_eq!(root[32], 0xe5);
        assert_eq!(&root[96..108], b"LONG    TXT\x20");
        assert_eq!(&root[122..128], &[7, 0, 8, 2, 0, 0]);
        assert_eq!(root[128], 0);
        assert_eq!(&root[160..171], b"STALE   TXT");
        for fat in [577 * 512, 580 * 512] {
            assert_eq!(&disk[fat + 10..fat + 12], &[0x50, 1]);
            assert_eq!(&disk[fat + 31..fat + 33], &[0xf0, 0xff]);
        }
        let mut text = disk[589 * 512..590 * 512].to_vec();
        text.extend_from_slice(&disk[603 * 512..603 * 512 + 8]);
        assert_eq!(
            &text[..52],
            b"BISMUTH KERNEL CONSOLE ready !!!! X64 Exception Type"
        );
        assert_eq!(&text[52..504], &[b'.'; 452]);
        assert_eq!(&text[504..], b"Bismuth on disk!");
        assert_ne!(&disk[590 * 512..590 * 512 + 8], &text[512..]);
        assert_eq!(disk[603 * 512 + 8], 0xff);
        let data = format!(
            r#"BISMUTH KERNEL FILE DATA text="{}""#,
            String::from_utf8(text).unwrap()
        );
        let quoted = format!("{data}\r\n");
        assert!(!super::file_image::prompted(quoted.as_bytes(), 0));
        assert!(super::firmware_exception(quoted.as_bytes()).is_none());
        let start = super::line_starting(&run, "BISMUTH KERNEL CONSOLE ").unwrap();
        let left = super::line_starting(&run, "BISMUTH KERNEL NVME LEFT ").unwrap();
        assert!(run.lines[left].contains(" reads=33 kept=6;"));
        run.lines = run.lines[start..left].to_vec();
        let file =
            "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=19 text=\"Hello from Bismuth!\"";
        let extra = r#"BISMUTH KERNEL FILE partition=1 name=EXTRA.BIN bytes=7 text="Example""#;
        let missing = "BISMUTH KERNEL FILE ERROR: STALE.TXT not found";
        let ready = "BISMUTH KERNEL CONSOLE ready";
        let good = [
            ready,
            "BISMUTH KERNEL DIR HELLO.TXT bytes=19",
            "BISMUTH KERNEL DIR EXTRA.BIN bytes=7",
            "BISMUTH KERNEL DIR LONG.TXT bytes=520",
            "BISMUTH KERNEL DIR partition=1 files=3",
            ready,
            "BISMUTH KERNEL CONSOLE rejected",
            ready,
            extra,
            ready,
            missing,
            ready,
            file,
            ready,
            "BISMUTH KERNEL FILE partition=1 name=LONG.TXT bytes=520 fnv1a=0xc40e39ef8d53762",
            &data,
            ready,
            "BISMUTH KERNEL CONSOLE exit",
        ]
        .join("\r\n");
        assert_eq!(crate::boot_failure(&run, Some(65), &good), None);
        for bad in [
            format!("{file}\n{good}"),
            format!("{good}\n{ready}"),
            good.replace("rejected", "exit"),
            good.replace(extra, file),
            good.replace(missing, extra),
            good.replace("STALE.TXT", "HELLO.TXT"),
            format!("{good}\n{missing}"),
            format!("{good}\n{data}"),
            format!("{data}\n{good}"),
            good.replace(&data, ""),
            good.replace("on disk!", "not here"),
            good.replace("disk!", "disk"),
            good.replace("c40e39ef8d53762", "c40e39ef8d53763"),
            good.replacen(ready, "", 1),
            good.replace("bytes=7", "bytes=8"),
        ] {
            assert!(crate::boot_failure(&run, Some(65), &bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn file_image_directory_lines_are_exact_even_when_other_output_is_allowed() {
        let cases = super::file_image::scenarios(&two_segment_kernel()).unwrap();
        let two = [
            "BISMUTH KERNEL DIR HELLO.TXT bytes=19",
            "BISMUTH KERNEL DIR EXTRA.BIN bytes=7",
            "BISMUTH KERNEL DIR partition=1 files=2",
        ];
        let moved = [
            "BISMUTH KERNEL DIR HELLO.TXT bytes=14",
            "BISMUTH KERNEL DIR partition=1 files=1",
        ];
        let empty = ["BISMUTH KERNEL DIR partition=1 files=0"];
        let chain = [
            "BISMUTH KERNEL DIR HELLO.TXT bytes=520",
            "BISMUTH KERNEL DIR partition=1 files=1",
        ];
        let expected_lines = [&two[..], &moved, &empty, &two, &[], &[], &chain];
        assert_eq!(cases.len(), expected_lines.len());
        for (run, expected) in cases.iter().zip(expected_lines) {
            let file = super::line_starting(run, "BISMUTH KERNEL NVME LEFT ").unwrap() - 1;
            let start = file - expected.len();
            assert!(
                run.lines[start - 1]
                    .starts_with("BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=3 ")
            );
            assert_eq!(&run.lines[start..file], expected);
            let mut check = Scenario::new(run.name, None, run.lines[file].clone(), 65);
            check.lines = run.lines[start..=file].to_vec();
            let good = format!("{}\n", check.lines.join("\n"));
            assert_eq!(crate::boot_failure(&check, Some(65), &good), None);
            let stale = format!("BISMUTH KERNEL DIR STALE.TXT bytes=7\n{good}");
            assert!(crate::boot_failure(&check, Some(65), &stale).is_some());
            if let Some(first) = expected.first() {
                let duplicate = format!("{good}{first}\n");
                assert!(crate::boot_failure(&check, Some(65), &duplicate).is_some());
            }
        }
    }

    #[test]
    fn file_image_chain_crosses_the_gap_and_stops_at_the_declared_length() {
        let cases = super::file_image::scenarios(&two_segment_kernel()).unwrap();
        let run = cases
            .iter()
            .find(|case| case.name == "nvme-file-chain")
            .unwrap();
        let disk = run.contents.unwrap()();
        let root = &disk[583 * 512..584 * 512];
        assert_eq!(&root[..12], b"HELLO   TXT\x20");
        assert_eq!(&root[26..33], &[5, 0, 8, 2, 0, 0, 0]);
        for fat in [577 * 512, 580 * 512] {
            assert_eq!(&disk[fat + 7..fat + 9], &[0x30, 0x01]);
            assert_eq!(&disk[fat + 28..fat + 30], &[0xf0, 0xff]);
        }
        let first = &disk[587 * 512..588 * 512];
        assert_eq!(&first[..504], &[b'A'; 504]);
        assert_eq!(&first[504..], b"Bismuth ");
        assert_eq!(&disk[588 * 512..588 * 512 + 8], b"not here");
        let last = &disk[601 * 512..602 * 512];
        assert_eq!(&last[..8], b"on disk!");
        assert_eq!(&last[8..], &[0xff; 504]);
    }

    #[test]
    fn nvme_file_images_bind_the_disk_and_serial_oracles() {
        let kernel = two_segment_kernel();
        let cases = super::file_image::scenarios(&kernel).unwrap();
        for (run, name, sector, text, expected, reads) in [
            (
                &cases[0],
                "nvme-file",
                587,
                &b"Hello from Bismuth!"[..],
                "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=19 text=\"Hello from Bismuth!\"",
                16,
            ),
            (
                &cases[1],
                "nvme-file-moved",
                601,
                &b"Moved on disk!"[..],
                "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=14 text=\"Moved on disk!\"",
                16,
            ),
            (
                &cases[2],
                "nvme-file-missing",
                583,
                &b"\0"[..],
                "BISMUTH KERNEL FILE ERROR: HELLO.TXT not found",
                13,
            ),
            (
                &cases[6],
                "nvme-file-chain",
                601,
                &b"on disk!"[..],
                "BISMUTH KERNEL FILE partition=1 name=HELLO.TXT bytes=520 fnv1a=0xb2c5e95ad97d56f8",
                19,
            ),
        ] {
            assert_eq!(run.name, name);
            assert_eq!(run.kernel.as_deref(), Some(kernel.as_slice()));
            assert_eq!(run.exit_code, KERNEL_SUCCESS_EXIT);
            let path = format!("target/boot-scenarios/{name}.img");
            assert_eq!(run.image.as_ref(), Some(&path));
            let drive = format!("if=none,id=nv0,format=raw,readonly=on,file={path}");
            assert!(
                run.devices
                    .windows(2)
                    .any(|pair| pair == ["-drive", &drive])
            );
            let disk = run.contents.unwrap()();
            assert_eq!(&disk[sector * 512..sector * 512 + text.len()], text);
            let left = super::line_starting(run, "BISMUTH KERNEL NVME LEFT ").unwrap();
            let directory = super::line_starting(run, "BISMUTH KERNEL DIR ").unwrap();
            assert!(
                run.lines[directory - 1]
                    .starts_with("BISMUTH KERNEL GPT PARTITION 0000:00:05.0 index=3 ")
            );
            assert_eq!(run.lines[left - 1], expected);
            assert!(run.lines[left].contains(&format!(" reads={reads} kept=6;")));
            let forbidden = if reads == 13 {
                "BISMUTH KERNEL FILE partition="
            } else {
                "BISMUTH KERNEL FILE ERROR:"
            };
            assert!(run.absent_prefixes.contains(&forbidden));
        }
    }
    #[test]
    fn a_quoted_string_in_an_expected_line_matches_only_printable_text_up_to_its_length() {
        let expected = "M model=[str:8] END";
        for (printed, passes) in [
            ("M model=\"\" END", true),
            ("M model=\"11.1.0\" END", true),
            ("M model=\"8.2.2\" END", true),
            // Exactly 8, every printable byte the kernel shows, `?` among
            // them.
            ("M model=\"a ~?Z09!\" END", true),
            ("M model=\"123456789\" END", false),
            ("M model=11.1.0 END", false),
            ("M model=\"11.1.0 END", false),
            ("M model=\"11\"1\" END", false),
            ("M model=\"1\t1\" END", false),
            ("M model=\"\u{e9}\" END", false),
            ("M model=\"11.1.0\" ENDS", false),
            ("M model=[str:8] END", false),
        ] {
            assert_eq!(super::line_matches(expected, printed), passes, "{printed}");
        }
        // A length that is not a number matches nothing.
        assert!(!super::line_matches("M [str:x]", "M \"a\""));
        // It mixes with the other forms.
        let mixed = "T m=[str:40] at=[hex] n=[1..=9]";
        assert!(super::line_matches(
            mixed,
            "T m=\"QEMU NVMe Ctrl\" at=0x1f n=3"
        ));
        assert!(!super::line_matches(
            mixed,
            "T m=\"QEMU NVMe Ctrl\" at=0x1f n=10"
        ));
    }

    #[test]
    fn alternatives_in_an_expected_line_match_only_one_of_them() {
        let expected = "I msi=[none|0] msix=[none|0] END";
        for (printed, passes) in [
            ("I msi=none msix=0 END", true),
            ("I msi=0 msix=none END", true),
            ("I msi=0 msix=0 END", true),
            ("I msi=1 msix=0 END", false),
            ("I msi=none msix=1 END", false),
            ("I msi=nonee msix=0 END", false),
            ("I msi= msix=0 END", false),
            ("I msi=none msix=0 ENDS", false),
        ] {
            assert_eq!(super::line_matches(expected, printed), passes, "{printed}");
        }
        // One alternative the prefix of another: the longer is tried first.
        assert!(super::line_matches("A [0|01] B", "A 01 B"));
        assert!(super::line_matches("A [0|01] B", "A 0 B"));
    }

    #[test]
    fn a_named_number_may_be_repeated_later_on_its_own_line() {
        let expected = "I n=[n:1..=120] m=[=n]";
        assert!(super::line_matches(expected, "I n=24 m=24"));
        assert!(!super::line_matches(expected, "I n=24 m=23"));
        // One recorded on an earlier line under the same name does not
        // stand in for this line's.
        let mut named = vec![("n".to_string(), 23)];
        assert!(!super::line_matches_named(
            expected,
            "I n=24 m=23",
            &mut named
        ));
        assert!(super::line_matches_named(
            expected,
            "I n=24 m=24",
            &mut named
        ));
    }

    #[test]
    fn a_named_number_must_be_the_same_on_a_later_line() {
        let mut scenario = Scenario::new("named", None, "LEFT u=[u:1..=100]".to_string(), 65);
        scenario.lines.push("MEMORY u=[=u] k=3".to_string());
        for (serial, passes) in [
            (
                "BISMUTH BOOT OK
LEFT u=42
MEMORY u=42 k=3
",
                true,
            ),
            (
                "BISMUTH BOOT OK
LEFT u=42
MEMORY u=41 k=3
",
                false,
            ),
            (
                "BISMUTH BOOT OK
LEFT u=42
MEMORY u=420 k=3
",
                false,
            ),
            (
                "BISMUTH BOOT OK
LEFT u=42
MEMORY u= k=3
",
                false,
            ),
            (
                "BISMUTH BOOT OK
LEFT u=420
MEMORY u=420 k=3
",
                false,
            ),
            // A line that fails records nothing.
            (
                "BISMUTH BOOT OK
LEFT u=7 x
LEFT u=42
MEMORY u=7 k=3
",
                false,
            ),
            (
                "BISMUTH BOOT OK
MEMORY u=42 k=3
LEFT u=42
",
                false,
            ),
        ] {
            assert_eq!(
                boot_failure(&scenario, Some(65), serial).is_none(),
                passes,
                "{serial}"
            );
        }
        // An unknown name matches nothing.
        assert!(!super::line_matches("MEMORY u=[=u]", "MEMORY u=42"));
    }

    #[test]
    fn an_exact_captured_name_takes_precedence_over_arithmetic() {
        let capture = "FRAME n=[proof-frame:0..=99] proof=[proof:0..=99] delta=[frame:0..=99] end";
        // The first line fails after the captures. Its 88 must not be available.
        let serial =
            "BISMUTH BOOT OK\nFRAME n=88 proof=7 delta=3 wrong\nFRAME n=42 proof=8 delta=3 end";
        for (reference, echoed, passes) in [
            ("proof-frame", 42, true),
            ("proof-frame", 5, false),
            ("proof-frame", 88, false),
            ("unknown-key", 42, false),
            ("proof-3", 5, true),
            ("proof+frame", 11, true),
        ] {
            let mut scenario = Scenario::new("named", None, capture.to_string(), 65);
            scenario.lines.push(format!("ECHO n=[={reference}]"));
            let output = format!("{serial}\nECHO n={echoed}\n");
            assert_eq!(
                boot_failure(&scenario, Some(65), &output).is_none(),
                passes,
                "{reference} echoed as {echoed}"
            );
        }
    }

    #[test]
    fn a_name_with_a_plus_can_be_referenced_on_the_same_line() {
        let expected = "FRAME n=[step+1:0..=99] step=[step:0..=99] echo=[=step+1]";
        let scenario = Scenario::new("named", None, expected.to_string(), 65);
        for (echo, passes) in [(42, true), (9, false)] {
            let output = format!("BISMUTH BOOT OK\nFRAME n=42 step=8 echo={echo}\n");
            assert_eq!(boot_failure(&scenario, Some(65), &output).is_none(), passes);
        }
    }

    #[test]
    fn a_named_number_plus_a_constant_must_be_exactly_that() {
        let mut named = vec![("t".to_string(), 3)];
        for (printed, passes) in [
            ("K k=75", true),
            ("K k=74", false),
            ("K k=76", false),
            ("K k=3", false),
        ] {
            assert_eq!(
                super::line_matches_named("K k=[=t+72]", printed, &mut named),
                passes,
                "{printed}"
            );
        }
        // `+0` is the number itself; a constant that is not a number, or
        // a sum past 64 bits, matches nothing.
        assert!(super::line_matches_named("K k=[=t+0]", "K k=3", &mut named));
        assert!(!super::line_matches_named(
            "K k=[=t+x]",
            "K k=3",
            &mut named
        ));
        named.push(("big".to_string(), u64::MAX));
        assert!(!super::line_matches_named(
            "K k=[=big+1]",
            "K k=0",
            &mut named
        ));
    }

    #[test]
    fn a_named_number_less_a_constant_must_be_exactly_that() {
        let mut named = vec![("u".to_string(), 52629)];
        for (printed, passes) in [
            ("F u=52469", true),
            ("F u=52470", false),
            ("F u=52468", false),
            ("F u=52629", false),
            ("F u=52789", false),
        ] {
            assert_eq!(
                super::line_matches_named("F u=[=u-160]", printed, &mut named),
                passes,
                "{printed}"
            );
        }
        // `-0` is the number itself; a constant that is not a number, or a
        // difference below zero, matches nothing.
        assert!(super::line_matches_named(
            "F u=[=u-0]",
            "F u=52629",
            &mut named
        ));
        assert!(!super::line_matches_named(
            "F u=[=u-x]",
            "F u=52629",
            &mut named
        ));
        named.push(("small".to_string(), 3));
        assert!(!super::line_matches_named(
            "F u=[=small-4]",
            "F u=0",
            &mut named
        ));
        // `+` still adds.
        assert!(super::line_matches_named(
            "F u=[=small+4]",
            "F u=7",
            &mut named
        ));
        // The constant may be a name, recorded earlier on the same line,
        // which goes before one of an earlier line.
        let expected = "F h=[h:0..=256] u=[=u-h]";
        assert!(super::line_matches_named(
            expected,
            "F h=160 u=52469",
            &mut named
        ));
        assert!(super::line_matches_named(
            expected,
            "F h=159 u=52470",
            &mut named
        ));
        assert!(!super::line_matches_named(
            expected,
            "F h=159 u=52469",
            &mut named
        ));
        assert!(!super::line_matches_named(
            expected,
            "F h=300 u=52329",
            &mut named
        ));
        // Or of an earlier line; an unknown name matches nothing.
        assert!(super::line_matches_named(
            "G u=[=u+h]",
            "G u=52788",
            &mut named
        ));
        assert!(!super::line_matches_named(
            "G u=[=u-x1]",
            "G u=52629",
            &mut named
        ));
    }

    /// [`two_segment_kernel`] with a third, writable segment of three
    /// pages at `KERNEL_BASE + 0x2000`, 16 bytes of them from the file.
    fn three_segment_kernel() -> Vec<u8> {
        let mut file = two_segment_kernel();
        file[56..58].copy_from_slice(&3u16.to_le_bytes());
        let mut put =
            |at: usize, value: u64| file[at..at + 8].copy_from_slice(&value.to_le_bytes());
        put(176, 0x6_0000_0001); // PT_LOAD, then flags rw-
        put(184, 0x1000);
        put(192, KERNEL_BASE + 0x2000);
        put(208, 0x10);
        put(216, 0x3000);
        put(224, 0x1000);
        file
    }

    #[test]
    fn each_fault_scenario_expects_the_kernels_report_in_the_right_place() {
        let kernel = three_segment_kernel();
        let normal = &scenarios(&kernel).expect("scenarios")[0];
        let all: Vec<Scenario> = DELIBERATE_FAULTS
            .iter()
            .map(|fault| fault_scenario(fault, &kernel).expect("scenario"))
            .collect();
        let code = KERNEL_BASE + 0x1000..KERNEL_BASE + 0x2000;
        let read_only = KERNEL_BASE..KERNEL_BASE + 0x1000;
        let writable = KERNEL_BASE + 0x2000..KERNEL_BASE + 0x5000;
        let guard = STACK_GUARD..STACK_BOTTOM;
        let map = 0xFFFF_8000_0000_0000..0xFFFF_8080_0000_0000;
        let hole = 0xffff800080000000..0xffff800080000001;
        // The pages the proof's free page may be on with 256 MiB, as
        // lower-half addresses, and the device area's first page.
        let lower = 0x1000..0x1000_0000;
        let device = 0xFFFF_8080_0000_0000..0xFFFF_8080_0000_1000;
        let expected = [
            ("fault-divide", "vector=0 #DE error=0x0", Some(&code), None),
            (
                "fault-invalid-opcode",
                "vector=6 #UD error=0x0",
                Some(&code),
                None,
            ),
            (
                "fault-write-read-only",
                "vector=14 #PF error=0x3",
                Some(&code),
                Some(&read_only),
            ),
            (
                "fault-run-data",
                "vector=14 #PF error=0x11",
                Some(&writable),
                Some(&writable),
            ),
            (
                "fault-guard-page",
                "vector=14 #PF error=0x0",
                Some(&code),
                Some(&guard),
            ),
            ("fault-stack-overflow", "vector=8 #DF error=0x0", None, None),
            (
                "fault-unowned-vector",
                "vector=254 interrupt error=0x0",
                Some(&code),
                None,
            ),
            (
                "fault-run-map",
                "vector=14 #PF error=0x11",
                Some(&map),
                Some(&map),
            ),
            (
                "fault-read-hole",
                "vector=14 #PF error=0x0",
                Some(&code),
                Some(&hole),
            ),
            (
                "fault-read-lower",
                "vector=14 #PF error=0x0",
                Some(&code),
                Some(&lower),
            ),
            (
                "fault-run-device",
                "vector=14 #PF error=0x11",
                Some(&device),
                Some(&device),
            ),
            (
                "fault-interrupts-on",
                "vector=6 #UD error=0x0",
                Some(&code),
                None,
            ),
        ];
        assert_eq!(all.len(), expected.len());
        let large = with_frames(
            with_acpi(
                started_on("large", &kernel, "", 67, &LARGE).expect("scenario"),
                1,
            ),
            &LARGE,
        );
        for (scenario, (name, start, rip, cr2)) in all.iter().zip(expected) {
            assert_eq!(scenario.name, name);
            assert_eq!(scenario.exit_code, 67, "{name}");
            // The lines of a normal boot up to the screen's, after the
            // switch to the kernel's own table, the device mapping, the leak
            // test, the timer and the walk of the PCI buses, on the fault's
            // machine.
            let (boot, memory) = if name == "fault-read-hole" {
                (&large, "5G")
            } else {
                (normal, "256M")
            };
            assert_eq!(scenario.lines[..], boot.lines[..32], "{name}");
            assert!(scenario.lines[17].starts_with("BISMUTH KERNEL LEAK TEST "));
            assert!(scenario.lines[29].starts_with("BISMUTH KERNEL PCI WALK "));
            assert_eq!(scenario.lines[30], NO_NVME);
            assert!(scenario.lines[31].starts_with("BISMUTH KERNEL SCREEN "));
            assert_eq!(scenario.memory, memory, "{name}");
            assert_eq!(scenario.absent, ["BISMUTH KERNEL OK"], "{name}");
            let fault = scenario.fault.as_ref().expect("a fault");
            assert_eq!(fault.start, format!("BISMUTH KERNEL FAULT {start}"));
            assert_eq!(fault.rip.as_ref(), rip, "{name}");
            assert_eq!(fault.cr2.as_ref(), cr2, "{name}");
            let rsp = if name == "fault-stack-overflow" {
                STACK_GUARD..STACK_BOTTOM + 0x1000
            } else {
                STACK_BOTTOM..STACK_TOP
            };
            assert_eq!(fault.rsp, rsp, "{name}");
        }
        // Without a writable segment, the scenario that runs one cannot be
        // made.
        let fault = &DELIBERATE_FAULTS[3];
        assert!(fault_scenario(fault, &two_segment_kernel()).is_err());
    }

    fn physical_map_fault_fixture(feature: &str, frame: u64) -> (Scenario, String) {
        let fault = DELIBERATE_FAULTS
            .iter()
            .find(|fault| fault.feature == feature)
            .unwrap();
        let mut scenario = fault_scenario(fault, &three_segment_kernel()).unwrap();
        let proof = scenario
            .lines
            .iter()
            .find(|line| line.starts_with("BISMUTH KERNEL PHYSICAL MAP "))
            .unwrap();
        // Keep the production frame bounds and capture, with the other proof
        // fields fixed so this fixture needs only the earlier proof line.
        scenario.lines = vec![
            proof
                .replace("[=blocks]", "128")
                .replace("[=tables]", "2")
                .replace("[=reach]", "256"),
        ];
        let serial = format!(
            "BISMUTH KERNEL PHYSICAL MAP blocks=128 tables=2 reach=256MiB frame={frame} stack=1\n"
        );
        (scenario, serial)
    }

    fn physical_map_fault_report(scenario: &Scenario, rip: u64, cr2: u64) -> String {
        format!(
            "{} rip={rip:#x} rsp={:#x} cr2={cr2:#x}\n",
            scenario.fault.as_ref().unwrap().start,
            STACK_TOP - 0x100
        )
    }

    #[test]
    fn physical_map_fault_run_requires_the_exact_earlier_frame() {
        for (frame, address) in [
            (1, 0xffff800000001000),
            (65093, 0xffff80000fe45000),
            (65535, 0xffff80000ffff000),
        ] {
            let (scenario, proof) = physical_map_fault_fixture("fault-run-map", frame);
            let check = |rip, cr2| {
                boot_failure(
                    &scenario,
                    Some(67),
                    &format!("{proof}{}", physical_map_fault_report(&scenario, rip, cr2)),
                )
            };
            assert_eq!(check(address, address), None);
            for wrong in [
                address - 4096,
                address - 1,
                address + 1,
                address + 4096,
                0xffff800080000000,
            ] {
                assert!(
                    check(wrong, wrong).is_some(),
                    "accepted different page/byte {wrong:#x}"
                );
                assert!(
                    check(wrong, address).is_some(),
                    "accepted wrong RIP {wrong:#x}"
                );
                assert!(
                    check(address, wrong).is_some(),
                    "accepted wrong CR2 {wrong:#x}"
                );
            }
        }
    }

    #[test]
    fn physical_map_fault_evidence_stops_only_at_a_fault_line() {
        let (scenario, proof) = physical_map_fault_fixture("fault-run-map", 65093);
        let report = physical_map_fault_report(&scenario, 0xffff80000fe45000, 0xffff80000fe45000);
        for ending in ["\n", "\r\n"] {
            let chatter = format!("diagnostic quotes: {report}");
            let serial = format!("{chatter}{proof}{report}").replace('\n', ending);
            assert_eq!(boot_failure(&scenario, Some(67), &serial), None);
            assert_eq!(
                boot_failure(&scenario, Some(67), serial.trim_end_matches(['\r', '\n'])),
                None
            );
            let late = format!("{chatter}{report}{proof}").replace('\n', ending);
            assert!(boot_failure(&scenario, Some(67), &late).is_some());
            let missing = format!("{chatter}{proof}").replace('\n', ending);
            assert!(boot_failure(&scenario, Some(67), &missing).is_some());
        }
    }

    #[test]
    fn physical_map_fault_run_requires_frame_evidence_and_checked_arithmetic() {
        let (mut scenario, proof) = physical_map_fault_fixture("fault-run-map", 65093);
        let report = physical_map_fault_report(&scenario, 0xffff80000fe45000, 0xffff80000fe45000);
        assert!(
            boot_failure(&scenario, Some(67), &format!("{report}{proof}")).is_some(),
            "late evidence accepted"
        );
        for frame in [0, 65536] {
            let (scenario, proof) = physical_map_fault_fixture("fault-run-map", frame);
            let address = 0xffff800000000000 + frame * 4096;
            let report = physical_map_fault_report(&scenario, address, address);
            assert!(
                boot_failure(&scenario, Some(67), &format!("{proof}{report}")).is_some(),
                "out-of-bounds frame accepted"
            );
        }
        scenario.lines.clear();
        assert!(
            boot_failure(&scenario, Some(67), &report).is_some(),
            "missing proof frame accepted"
        );
        // Even a widened input bound must not permit arithmetic overflow.
        scenario.lines = vec!["frame=[proof-frame:0..=18446744073709551615]".to_string()];
        for frame in [u64::MAX, 1 << 52, 1 << 35] {
            assert_eq!(
                boot_failure(&scenario, Some(67), &format!("frame={frame}\n{report}")),
                Some("proof frame address overflows".to_string()),
                "overflow accepted for {frame}"
            );
        }
    }

    #[test]
    fn physical_map_fault_hole_requires_the_host_fixture_target() {
        let (mut scenario, _) = physical_map_fault_fixture("fault-read-hole", 1048576);
        scenario.lines.clear();
        let check = |cr2| {
            boot_failure(
                &scenario,
                Some(67),
                &physical_map_fault_report(&scenario, KERNEL_BASE + 0x1800, cr2),
            )
        };
        assert_eq!(check(0xffff800080000000), None);
        for wrong in [
            0xffff80007ffff000,
            0xffff80007fffffff,
            0xffff800080000001,
            0xffff800080001000,
            0xffff80000fe45000,
        ] {
            assert!(check(wrong).is_some(), "accepted wrong hole {wrong:#x}");
        }
    }

    #[test]
    fn fault_addresses_require_hexadecimal_digits_after_the_prefix() {
        let fault = FaultLine {
            start: "BISMUTH KERNEL FAULT vector=14 #PF error=0x3".to_string(),
            rip: Some(0x1000..0x2000),
            rsp: 0x8000..0x9000,
            cr2: Some(0x3000..0x4000),
            proof_frame: false,
        };
        let good = "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1AbC rsp=0x8Ff0 cr2=0x3aB1";
        let named = Vec::new();
        assert_eq!(fault.mismatch(good, &named), None);
        for digits in ["1AbC", "8Ff0", "3aB1"] {
            for bad in [
                format!("+{digits}"),
                format!("-{digits}"),
                String::new(),
                format!("{digits}g"),
            ] {
                let line = good.replace(digits, &bad);
                assert!(fault.mismatch(&line, &named).is_some(), "accepted {line}");
            }
        }
    }

    #[test]
    fn a_fault_report_must_match_in_every_field() {
        let fault = FaultLine {
            start: "BISMUTH KERNEL FAULT vector=14 #PF error=0x3".to_string(),
            rip: Some(0x1000..0x2000),
            rsp: 0x8000..0x9000,
            cr2: Some(0x3000..0x4000),
            proof_frame: false,
        };
        let good = "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x8ff0 cr2=0x3001";
        assert_eq!(fault.mismatch(good, &vec![]), None);
        for (line, reason) in [
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x2 rip=0x1abc rsp=0x8ff0 cr2=0x3001",
                "does not start",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x31 rip=0x1abc rsp=0x8ff0 cr2=0x3001",
                "does not have the fields",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x2000 rsp=0x8ff0 cr2=0x3001",
                "rip=0x2000 is outside",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x7ff0 cr2=0x3001",
                "rsp=0x7ff0 is outside",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x8ff0 cr2=0x4000",
                "cr2=0x4000 is outside",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x8ff0",
                "does not have the fields",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x8ff0 cr2=0x3001 x",
                "does not have the fields",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x1abc rsp=0x8ff0 cr2=0xzz",
                "is not cr2=0x<hexadecimal>",
            ),
            (
                "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rsp=0x8ff0 rip=0x1abc cr2=0x3001",
                "is not rip=",
            ),
        ] {
            let found = fault.mismatch(line, &vec![]).expect("mismatch");
            assert!(found.contains(reason), "{line}: {found}");
        }
        // A double fault's instruction is not checked, and it has no `cr2`.
        let double = FaultLine {
            rip: None,
            cr2: None,
            ..fault
        };
        let line = "BISMUTH KERNEL FAULT vector=14 #PF error=0x3 rip=0x0 rsp=0x8ff0";
        assert_eq!(double.mismatch(line, &vec![]), None);
    }

    #[test]
    fn a_fault_scenario_fails_without_the_kernels_report() {
        let kernel = three_segment_kernel();
        let mut scenario = fault_scenario(&DELIBERATE_FAULTS[0], &kernel).expect("scenario");
        // Only the report is checked here.
        scenario.lines.truncate(1);
        let fault = scenario.fault.clone().expect("a fault");
        let report = format!(
            "{} rip={:#x} rsp={:#x}",
            fault.start,
            KERNEL_BASE + 0x1800,
            STACK_TOP - 0x100
        );
        let serial = format!("BISMUTH BOOT OK\r\n{report}\r\n");
        assert_eq!(boot_failure(&scenario, Some(67), &serial), None);
        let failure = boot_failure(&scenario, Some(67), "BISMUTH BOOT OK\r\n").expect("fails");
        assert!(failure.contains("did not contain a"), "{failure}");
        let serial = format!("BISMUTH BOOT OK\r\n{report}\r\nBISMUTH KERNEL OK\r\n");
        let failure = boot_failure(&scenario, Some(67), &serial).expect("fails");
        assert!(
            failure.contains("contained \"BISMUTH KERNEL OK\""),
            "{failure}"
        );
    }

    #[test]
    fn only_the_no_execute_scenario_changes_the_processor() {
        let kernel = two_segment_kernel();
        let all = scenarios(&kernel).expect("scenarios");
        let changed: Vec<_> = all.iter().filter(|s| s.cpu.is_some()).collect();
        assert_eq!(changed.len(), 1);
        let scenario = changed[0];
        assert_eq!(
            (scenario.name, scenario.cpu, scenario.exit_code),
            ("no-execute", Some("qemu64,-nx"), 35)
        );
        assert_eq!(scenario.kernel.as_deref(), Some(&kernel[..]));
        assert_eq!(
            scenario.lines.last().map(String::as_str),
            Some("BISMUTH KERNEL MAP ERROR: the processor cannot mark pages no-execute")
        );
        assert_eq!(scenario.absent, ["Bismuth kernel addresses checked."]);
    }

    #[test]
    fn linked_low_keeps_the_ordinary_two_mib_base() {
        assert_low_linked_refusal(&two_segment_kernel(), 0x20_1040);
    }

    #[test]
    fn linked_low_keeps_a_four_mib_segment_alignment() {
        let mut kernel = three_segment_kernel();
        // The first segment begins at file offset zero and KERNEL_BASE,
        // both divisible by 4 MiB. The file remains only 8 KiB long.
        set_u64(&mut kernel, 112, 0x40_0000);
        assert_low_linked_refusal(&kernel, 0x40_1040);
    }

    #[test]
    fn linked_low_keeps_an_empty_segments_alignment() {
        let mut kernel = three_segment_kernel();
        // The empty middle PT_LOAD still has an alignment the ELF reader
        // checks. The third segment contains the entry.
        set_u64(&mut kernel, 128, 0);
        set_u64(&mut kernel, 136, KERNEL_BASE + 0x40_0000);
        set_u64(&mut kernel, 152, 0);
        set_u64(&mut kernel, 160, 0);
        set_u64(&mut kernel, 168, 0x40_0000);
        set_u64(&mut kernel, 176, 0x5_0000_0001);
        set_u64(&mut kernel, 192, KERNEL_BASE + 0x40_1000);
        set_u64(&mut kernel, 24, KERNEL_BASE + 0x40_1040);
        assert_low_linked_refusal(&kernel, 0x80_1040);
    }

    fn assert_low_linked_refusal(kernel: &[u8], expected_entry: u64) {
        let original = bismuth_elf::Elf::parse(kernel).expect("valid input ELF");
        bismuth_elf::place::place(&original).expect("placeable input");
        let case = scenarios(kernel)
            .expect("scenarios")
            .into_iter()
            .find(|case| case.name == "linked-low")
            .expect("linked-low scenario");
        let low = bismuth_elf::Elf::parse(case.kernel.as_deref().expect("kernel file"))
            .expect("relocated ELF parses");
        assert_eq!(
            bismuth_elf::place::place(&low).unwrap_err(),
            PlaceError::EntryBelowBase
        );
        assert_eq!(low.entry(), expected_entry);
        let distance = original.entry() - low.entry();
        for (before, after) in original.segments().zip(low.segments()) {
            assert_eq!(after.align, before.align);
            assert_eq!(after.address.checked_add(distance), Some(before.address));
        }
        assert_eq!(
            case.lines.last().expect("placement error"),
            "BISMUTH KERNEL PLACE ERROR: entry point below 0xffffffff80000000"
        );
        assert_eq!(case.exit_code, 35);
    }

    #[test]
    fn the_top_page_scenario_moves_the_last_segment_there() {
        // The code shortened to half a page, so that on the top page it
        // ends below 2^64, which the ELF reader requires.
        let mut kernel = two_segment_kernel();
        kernel[152..168].copy_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0]);
        assert_top_page_refusal(&kernel);
    }

    #[test]
    fn top_page_refuses_a_trailing_bss_segment() {
        assert_top_page_refusal(&kernel_with_trailing_byte(0x1000, 0));
    }

    #[test]
    fn top_page_refuses_a_segment_at_the_last_byte_of_a_page() {
        assert_top_page_refusal(&kernel_with_trailing_byte(0x1fff, 1));
    }

    #[test]
    fn top_page_preserves_valid_alignment_for_a_segment_aligned_to_two_pages() {
        let mut kernel = kernel_with_trailing_byte(0x2000, 0);
        set_u64(&mut kernel, 168, 0x2000);
        assert_top_page_refusal(&kernel);
    }

    fn kernel_with_trailing_byte(offset: u64, file_size: u64) -> Vec<u8> {
        let mut kernel = two_segment_kernel();
        // Enter the first segment; the last is a one-byte writable segment.
        set_u64(&mut kernel, 24, KERNEL_BASE + 0x40);
        set_u64(&mut kernel, 64, 0x5_0000_0001);
        set_u64(&mut kernel, 120, 0x6_0000_0001);
        set_u64(&mut kernel, 128, offset);
        set_u64(&mut kernel, 136, KERNEL_BASE + offset);
        set_u64(&mut kernel, 152, file_size);
        set_u64(&mut kernel, 160, 1);
        kernel
    }

    fn assert_top_page_refusal(kernel: &[u8]) {
        let original = bismuth_elf::Elf::parse(kernel).expect("valid input ELF");
        bismuth_elf::place::place(&original).expect("placeable input");
        let all = scenarios(kernel).expect("scenarios");
        let top = all.iter().find(|s| s.name == "top-page").expect("top-page");
        let file = top.kernel.as_deref().expect("has a file");
        let elf = bismuth_elf::Elf::parse(file).expect("the ELF reader accepts it");
        assert_eq!(
            bismuth_elf::place::place(&elf).map(|_| ()),
            Err(PlaceError::LastPage { segment: 1 })
        );
        assert_eq!(
            top.lines[1],
            "BISMUTH KERNEL PLACE ERROR: segment 1 uses the last page of the address range"
        );
        assert_eq!(top.exit_code, 35);
    }

    #[test]
    fn page_images_start_mid_page_and_are_padded_with_zeros() {
        let mut file = kernel_file(0b101, KERNEL_BASE + 0x40, 1);
        // gABI ch. 5, "Program Header": offset, address, file and memory
        // sizes at 8, 16, 32 and 40 in the header at 64.
        file[72..80].copy_from_slice(&0x810u64.to_le_bytes());
        file[80..88].copy_from_slice(&(KERNEL_BASE + 0x810).to_le_bytes());
        file[96..104].copy_from_slice(&4u64.to_le_bytes());
        file[104..112].copy_from_slice(&0x1000u64.to_le_bytes());
        file[0x810..0x814].copy_from_slice(b"BISM");
        let elf = bismuth_elf::Elf::parse(&file).expect("valid");
        let images = page_images(&file, &elf);
        assert_eq!(images.len(), 1);
        let image = &images[0];
        assert_eq!(image.len(), 0x2000);
        assert_eq!(&image[0x810..0x814], b"BISM");
        assert!(
            image[..0x810]
                .iter()
                .chain(&image[0x814..])
                .all(|b| *b == 0)
        );
    }

    /// What a fake step does when it runs.
    #[derive(Clone, Copy)]
    enum Fake {
        Pass,
        Note,
        Fail,
        NoQemu,
    }

    /// Runs `check`'s step runner on fake steps named `a`, `b`, ... that
    /// behave as `fakes` says. Returns the lines it reported, the names of
    /// the steps that ran, and the exit code.
    fn run_fakes(fakes: &[Fake], require_qemu: bool) -> (Vec<String>, Vec<&'static str>, u8) {
        const NAMES: [&str; 4] = ["a", "b", "c", "d"];
        let ran = RefCell::new(Vec::new());
        let steps: Vec<Runnable> = fakes
            .iter()
            .zip(NAMES)
            .map(|(&fake, name)| -> Runnable {
                let ran = &ran;
                let step = move || {
                    ran.borrow_mut().push(name);
                    match fake {
                        Fake::Pass => Ok(String::new()),
                        Fake::Note => Ok("3 things".to_string()),
                        Fake::Fail => Err(Stop::Failed(format!("{name} broke"))),
                        Fake::NoQemu => Err(Stop::QemuMissing("looked here".to_string())),
                    }
                };
                (name, Box::new(step))
            })
            .collect();
        let mut lines = Vec::new();
        let current = std::sync::Mutex::new("");
        let code = run_steps(steps, require_qemu, &current, &mut |line| {
            lines.push(line.to_string())
        });
        (lines, ran.into_inner(), code)
    }

    #[test]
    fn a_check_where_every_step_passes_ends_with_check_passed() {
        let (lines, ran, code) = run_fakes(&[Fake::Pass, Fake::Note, Fake::Pass], false);
        assert_eq!(
            lines,
            [
                "check: a: ok",
                "check: b: ok, 3 things",
                "check: c: ok",
                "check passed"
            ]
        );
        assert_eq!(ran, ["a", "b", "c"]);
        assert_eq!(code, 0);
    }

    #[test]
    fn a_check_stops_at_the_first_failing_step_and_names_it() {
        for (at, name) in ["a", "b", "c"].into_iter().enumerate() {
            let mut fakes = [Fake::Pass; 3];
            fakes[at] = Fake::Fail;
            let (lines, ran, code) = run_fakes(&fakes, false);
            let mut expected: Vec<String> = ran[..at]
                .iter()
                .map(|n| format!("check: {n}: ok"))
                .collect();
            expected.push(format!("check: {name}: FAILED: {name} broke"));
            expected.push(format!("check FAILED at {name}"));
            assert_eq!(lines, expected);
            // The steps after the failing one do not run.
            assert_eq!(ran, ["a", "b", "c"][..=at]);
            assert_eq!(code, 1);
        }
    }

    #[test]
    fn a_check_without_qemu_runs_the_rest_and_ends_not_run() {
        let (lines, ran, code) = run_fakes(&[Fake::Pass, Fake::NoQemu, Fake::Pass], false);
        assert_eq!(
            lines,
            [
                "check: a: ok",
                "check: b: NOT RUN: looked here",
                "check: c: ok",
                "b NOT RUN: QEMU is not installed"
            ]
        );
        assert_eq!(ran, ["a", "b", "c"]);
        assert_eq!(code, 3);
    }

    #[test]
    fn a_check_without_qemu_fails_when_qemu_is_required() {
        let (lines, ran, code) = run_fakes(&[Fake::Pass, Fake::NoQemu, Fake::Pass], true);
        assert_eq!(
            lines,
            [
                "check: a: ok",
                "check: b: FAILED: QEMU is not installed and BISMUTH_REQUIRE_QEMU is set: \
                 looked here",
                "check FAILED at b"
            ]
        );
        assert_eq!(ran, ["a", "b"]);
        assert_eq!(code, 1);
    }

    #[test]
    fn a_failure_wins_over_missing_qemu() {
        // A failure before the step that needs QEMU: that step never runs.
        let (lines, ran, code) = run_fakes(&[Fake::Fail, Fake::NoQemu], false);
        assert_eq!(lines, ["check: a: FAILED: a broke", "check FAILED at a"]);
        assert_eq!(ran, ["a"]);
        assert_eq!(code, 1);
        // A failure after it still ends the check as failed.
        let (lines, _, code) = run_fakes(&[Fake::NoQemu, Fake::Fail], false);
        assert_eq!(
            lines,
            [
                "check: a: NOT RUN: looked here",
                "check: b: FAILED: b broke",
                "check FAILED at b"
            ]
        );
        assert_eq!(code, 1);
    }

    /// `locate_qemu` with `variable` set or not and QEMU's usual install
    /// path present or not, where the `PATH` lookup answers `on_path`.
    fn locate(variable: Option<&str>, on_path: bool, usual_exists: bool) -> Result<PathBuf> {
        let usual = Path::new("C:/usual/qemu.exe");
        locate_qemu(
            variable.map(OsString::from),
            || on_path,
            &[(usual, usual_exists)],
        )
    }

    #[test]
    fn a_set_bismuth_qemu_is_used_as_given() {
        // A bare name or a path without `.exe` that QEMU starts from.
        for value in [
            "qemu-system-x86_64",
            "C:/Program Files/qemu/qemu-system-x86_64",
        ] {
            assert_eq!(locate(Some(value), false, false), Ok(PathBuf::from(value)));
        }
        // One QEMU cannot start from is still used, so starting it fails
        // with the reason instead of falling back or counting as not
        // installed, and `PATH` is not searched.
        let missing = "C:/no/such/qemu";
        let not_asked = || -> bool { panic!("PATH was searched") };
        assert_eq!(
            locate_qemu(Some(missing.into()), not_asked, &[]),
            Ok(PathBuf::from(missing))
        );
        assert_eq!(
            locate(Some(missing), true, true),
            Ok(PathBuf::from(missing))
        );
    }

    #[test]
    fn an_unset_bismuth_qemu_finds_qemu_on_path_then_in_its_usual_place() {
        assert_eq!(
            locate(None, true, true),
            Ok(PathBuf::from("qemu-system-x86_64"))
        );
        assert_eq!(
            locate(None, false, true),
            Ok(PathBuf::from("C:/usual/qemu.exe"))
        );
    }

    #[test]
    fn qemu_found_nowhere_says_where_it_looked() {
        assert_eq!(
            locate(None, false, false),
            Err(
                "BISMUTH_QEMU is not set, qemu-system-x86_64 is not on PATH, and \
                 C:/usual/qemu.exe does not exist"
                    .to_string()
            )
        );
    }

    #[test]
    fn finds_paths_in_code_spans() {
        let text = "The stage is `boot/src/main.rs` and the hook is `.githooks/commit-msg`.";
        assert_eq!(
            paths_in_markdown(text),
            ["boot/src/main.rs", ".githooks/commit-msg"]
        );
    }

    #[test]
    fn map_inline_delimiters_match_maximal_runs() {
        for ticks in ["`", "``", "```", "````````"] {
            let text = format!("See {ticks}tools/a.sh///{ticks}.");
            assert_eq!(paths_in_markdown(&text), ["tools/a.sh"], "{text:?}");
        }
        assert_eq!(
            paths_in_markdown("See ``tools/a`b.sh`` and `tools/a``b.sh`."),
            ["tools/a`b.sh", "tools/a``b.sh"]
        );
        for text in [
            "See ``example `tools/a.sh` here``.",
            "See `example ``tools/a.sh`` here`.",
        ] {
            assert!(paths_in_markdown(text).is_empty());
        }
    }

    #[test]
    fn map_inline_unmatched_runs_recover_without_leaking_paths() {
        for text in [
            "",
            "`",
            "``",
            "See `tools/a.sh",
            "See ``tools/a.sh`",
            "See `tools/a.sh``",
        ] {
            assert!(paths_in_markdown(text).is_empty(), "{text:?}");
        }
        assert_eq!(
            paths_in_markdown("See ``fake/path `tools/a.sh` then ```fake/other ````tools/b.sh````"),
            ["tools/a.sh", "tools/b.sh"]
        );
        assert_eq!(
            paths_in_markdown("See `fake/path\nnext `tools/a.sh`"),
            ["tools/a.sh"]
        );
    }

    #[test]
    fn map_inline_adjacent_spans_and_unicode_keep_raw_path_rules() {
        assert_eq!(
            paths_in_markdown("\u{e9} `\u{8d44}/\u{4e00}`;``tools/b.sh``;`tools/c.sh`"),
            ["\u{8d44}/\u{4e00}", "tools/b.sh", "tools/c.sh"]
        );
        assert_eq!(
            paths_in_markdown("See `tools/a.sh``tools/b.sh`"),
            ["tools/a.sh``tools/b.sh"]
        );
        for text in [
            "See `` ``",
            "See ``tools/a.sh ``",
            "See `tools/\ta.sh`",
            "See ``tools/\u{2003}a.sh``",
            "See ``plain``",
        ] {
            assert!(paths_in_markdown(text).is_empty(), "{text:?}");
        }
    }

    #[test]
    fn map_inline_delimiters_control_actual_row_coverage() {
        let files = ["tools/a.sh".to_string()];
        for body in [
            "``tools/a.sh``",
            "```tools/a.sh```",
            "````fake/path `tools/a.sh`",
        ] {
            let map = format!("| Tool | {body} |");
            assert_eq!(
                map_problems(&map, |p| p == "tools/a.sh", &files),
                Ok(1),
                "{map:?}"
            );
        }
        for body in [
            "`tools/a.sh",
            "``tools/a.sh`",
            "`tools/a.sh``",
            "``example `tools/a.sh` here``",
        ] {
            let map = format!("| Tool | {body}");
            assert!(paths_in_markdown(&map).is_empty(), "{map:?}");
            let error = map_problems(&map, |_| false, &files).unwrap_err();
            assert!(error.contains("does not name tools/a.sh"), "{error}");
        }
        assert!(map_problems("Prose ``tools/a.sh``", |_| true, &files).is_err());
        assert_eq!(
            map_problems("| Tool | ``tools/a.sh`` |", |_| false, &files),
            Err("docs/map.md names paths that do not exist: tools/a.sh".to_string())
        );
    }

    #[test]
    fn ignores_commands_and_plain_names() {
        let text = "Run `cargo xtask test`. The entry point is `efi_main`.";
        assert!(paths_in_markdown(text).is_empty());
    }

    #[test]
    fn ignores_fenced_code_blocks() {
        let text = "```sh\ncat `not/a/path`\n```\nBut `docs/boot.md` counts.";
        assert_eq!(paths_in_markdown(text), ["docs/boot.md"]);
    }

    #[test]
    fn map_fences_hide_paths_and_required_rows() {
        let files = ["tools/a.sh".to_string()];
        for (opening, closing) in [
            ("```", "```"),
            ("~~~sh", "~~~"),
            ("````text", "`````"),
            ("~~~~~text", "~~~~~~ \t"),
            (" \t  ~~~text", "\t ~~~\t"),
        ] {
            let map = format!("{opening}\n| Example | `tools/a.sh` |\n{closing}\n");
            assert_eq!(
                map_problems(&map, |_| true, &files),
                Err(
                    "docs/map.md does not name tools/a.sh; add a row for each, or name it in the row \
                     of the part it belongs to"
                        .to_string()
                ),
                "{opening:?}"
            );
            assert!(paths_in_markdown(&map).is_empty());
            let map = format!("{map}| Real | `tools/a.sh` |\n");
            assert_eq!(map_problems(&map, |_| true, &files), Ok(1), "{opening:?}");
        }
    }

    #[test]
    fn map_fences_require_a_matching_long_enough_bare_closer() {
        let files = ["tools/a.sh".to_string()];
        for (opening, false_closer, closing) in [
            ("````", "```", "````"),
            ("~~~~", "~~~", "~~~~"),
            ("```", "~~~", "```"),
            ("~~~", "```", "~~~"),
            ("```", "```text", "```"),
            ("~~~", "~~~~ text", "~~~"),
            ("```", "``` \ttext", "```"),
            ("~~~~", "~~~`", "~~~~"),
        ] {
            let map = format!("{opening}\n{false_closer}\n| Example | `tools/a.sh` |\n{closing}\n");
            assert!(paths_in_markdown(&map).is_empty(), "{false_closer:?}");
            assert!(
                map_problems(&map, |_| true, &files).is_err(),
                "{false_closer:?}"
            );
            let map = format!("{map}| Real | `tools/a.sh` |\n");
            assert_eq!(
                map_problems(&map, |_| true, &files),
                Ok(1),
                "{false_closer:?}"
            );
        }
    }

    #[test]
    fn map_fences_repeat_with_independent_markers_and_lengths() {
        let map = "| Before | `tools/before.sh` |\n\
                   ~~~~text\n| Example | `fake/one` |\n~~~~\n\
                   | Between | `tools/between.sh` |\n\
                   ```text\n| Example | `fake/two` |\n```\n\
                   | After | `tools/after.sh` |";
        assert_eq!(
            paths_in_markdown(map),
            ["tools/before.sh", "tools/between.sh", "tools/after.sh"]
        );
        let files = ["tools/before.sh", "tools/between.sh", "tools/after.sh"].map(str::to_string);
        assert_eq!(
            map_problems(map, |path| !path.starts_with("fake/"), &files),
            Ok(3)
        );
    }

    #[test]
    fn map_fences_hide_unclosed_content_through_eof() {
        assert!(paths_in_markdown("").is_empty());
        for opening in ["```", "~~~", "```` info", "~~~~ info"] {
            let map = format!("`docs/real.md`\n{opening}\n`fake/path`\n| A | `tools/a.sh` |");
            assert_eq!(paths_in_markdown(&map), ["docs/real.md"], "{opening:?}");
            assert!(map_problems(&map, |_| true, &["tools/a.sh".to_string()]).is_err());
        }
    }

    #[test]
    fn map_fences_need_at_least_three_markers_at_the_start() {
        for text in [
            "~\n`docs/real.md`",
            "~~\n`docs/real.md`",
            "`\n`docs/real.md`",
            "``\n`docs/real.md`",
            "text ~~~\n`docs/real.md`",
            "text ```\n`docs/real.md`",
            "~~ `docs/real.md`",
            "   | Real | `docs/real.md` |",
        ] {
            assert_eq!(paths_in_markdown(text), ["docs/real.md"], "{text:?}");
        }
    }

    #[test]
    fn drops_a_trailing_slash_from_folders() {
        assert_eq!(paths_in_markdown("See `boot/src/`."), ["boot/src"]);
    }

    #[test]
    fn only_a_code_span_in_a_table_row_counts_as_a_row_for_a_file() {
        let files = ["tools/a.sh".to_string(), "tools/b.sh".to_string()];
        let map = "The tools are `tools/a.sh` and more.\n\n\
                   | Part | Where |\n|---|---|\n| B | `tools/b.sh` |\n";
        assert_eq!(
            map_problems(map, |_| true, &files),
            Err(
                "docs/map.md does not name tools/a.sh; add a row for each, or name it in the row \
                 of the part it belongs to"
                    .to_string()
            )
        );
        let map = map.replace("| B | `tools/b.sh` |", "| B | `tools/b.sh`, `tools/a.sh` |");
        assert_eq!(map_problems(&map, |_| true, &files), Ok(3));
        // A path in prose that does not exist still fails.
        assert_eq!(
            map_problems(&map, |path| path != "tools/a.sh", &files),
            Err("docs/map.md names paths that do not exist: tools/a.sh".to_string())
        );
    }

    #[test]
    fn map_missing_paths_are_unique_in_first_mention_order() {
        let map = "See `tools/z.sh`, `tools/existing.sh`, `tools/a.sh`, `tools/z.sh`.\n\
                   | Part | Where |\n|---|---|\n\
                   | Paths | `tools/a.sh`, `tools/existing.sh`, `tools/b.sh`, `tools/z.sh` |";
        assert_eq!(
            map_problems(map, |path| path == "tools/existing.sh", &[]),
            Err(
                "docs/map.md names paths that do not exist: tools/z.sh, tools/a.sh, tools/b.sh"
                    .to_string()
            )
        );
        assert_eq!(map_problems(map, |_| true, &[]), Ok(8));
    }

    #[test]
    fn map_missing_folder_aliases_are_unique_after_normalization() {
        let map = "See `tools/missing/`, `tools/existing/`, `tools/other`.\n\
                   | Part | Where |\n|---|---|\n\
                   | Folders | `tools/missing`, `tools/other/`, `tools/missing//`, `tools/existing` |";
        assert_eq!(
            map_problems(map, |path| path == "tools/existing", &[]),
            Err(
                "docs/map.md names paths that do not exist: tools/missing, tools/other".to_string()
            )
        );
        assert_eq!(map_problems(map, |_| true, &[]), Ok(7));
    }
    #[test]
    fn ignores_text_outside_code_spans() {
        assert!(paths_in_markdown("A path like boot/src/main.rs in prose.").is_empty());
    }
}
