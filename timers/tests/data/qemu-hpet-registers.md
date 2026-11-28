# The registers in `qemu-hpet-registers.bin`

The 1024 bytes of registers of QEMU's HPET on the machine `cargo xtask test`
boots, read out of QEMU while the firmware waited in its boot menu. The
test `reads_the_registers_of_qemus_hpet` in `timers/src/tests.rs` reads
them. The HPET table that points at them is not stored again: the test
`reads_the_hpet_table_qemu_generates` reads it from the ACPI tables in
`acpi/tests/data/qemu-q35.bin`, captured as `acpi/tests/data/qemu-q35.md`
says, where it is the table at `0x0F777000` and gives the base address
`0xFED00000`.

## What the file holds

1024 bytes, little-endian 64-bit registers at their offsets (IA-PC HPET
Specification 1.0a, section 2.3, "Register Overview"):

| Offset | Register | Value |
|---|---|---|
| `000h` | General capabilities and ID | `0x00989680_8086A201` |
| `010h` | General configuration | `0` |
| `020h` | General interrupt status | `0` |
| `0F0h` | Main counter | `0` |
| `100h`, `120h`, `140h` | Timers 0, 1 and 2, configuration and capability | `0x00FF0104_00000030` |
| `108h`, `128h`, `148h` | Timers 0, 1 and 2, comparator | `0xFFFFFFFF_FFFFFFFF` |
| `110h`, `130h`, `150h` | Timers 0, 1 and 2, message route | `0` |

Every other byte is zero. What that means:

- a counter period of `0x00989680` fs, which is 10 ns: the counter runs at
  100 MHz, inside the specification's limit of 100 ns;
- Intel's vendor ID, legacy replacement routing possible, a 64-bit counter,
  timers 0 to 2, revision 1; the low half is the same as the table's event
  timer block ID;
- the firmware never turned the counter on, so the configuration, the
  interrupt status and the counter are as after reset, and so are the
  timers' writable bits;
- each timer can run periodically and has a 64-bit comparator, cannot
  deliver messages, and can be routed to I/O APIC inputs 2, 8 and 16 to 23.

QEMU's `info qtree` described the device the same way (its interrupt line
entries left out):

```text
  dev: hpet, id ""
    timers = 3 (0x3)
    msi = false
    hpet-intcap = 16711940 (0xff0104)
    mmio 00000000fed00000/0000000000000400
```

Because the counter was stopped, the capture shows no counting; a running
counter can only be seen from a guest program.

## How it was captured

The same way as `nvme/tests/data/qemu-registers.md`: QEMU 11.1.0
(`qemu-system-x86_64 --version`: v11.1.0-12130-ge470268ff4) on Windows,
with the firmware QEMU ships (`share/edk2-x86_64-code.fd`, and a fresh copy
of `share/edk2-i386-vars.fd` as `vars.fd`), the machine options
`cargo xtask test` uses and an empty folder as the disk, so the firmware
stops in its boot menu. No guest program runs and no Bismuth code is
involved. Twenty seconds in, QEMU's monitor printed `info qtree` and saved
1024 bytes from the base address the HPET table gives. A throwaway Python
script sent the monitor commands on standard input, eight seconds apart; in
shell terms:

```sh
(sleep 20; echo "info qtree"; sleep 8
 echo "pmemsave 0xFED00000 0x400 regs.bin"; sleep 8; echo quit) |
  qemu-system-x86_64 -machine q35 -m 256M -nic none -display none \
    -monitor stdio -serial none \
    -drive if=pflash,format=raw,readonly=on,file=edk2-x86_64-code.fd \
    -drive if=pflash,format=raw,file=vars.fd \
    -drive format=raw,file=fat:rw:empty
```

`pmemsave` reads through QEMU's view of physical memory, so the registers,
which QEMU emulates rather than keeps in RAM, read as they would for the
guest. `regs.bin` is the file. A second capture the same way gave the same
1024 bytes.

The script also asked for `info pit`, to see the interval timer's clock;
this QEMU has no such command, so the interval timer's rate is not checked
against QEMU. `info qtree` shows only its port, `iobase = 64 (0x40)`.
