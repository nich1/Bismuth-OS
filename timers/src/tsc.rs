//! What the processor reports about its time-stamp counter, decoded from
//! the values `CPUID` left in its registers. The caller executes `CPUID`;
//! nothing here does.
//!
//! Two documents are followed, as each function says: the Intel 64 and
//! IA-32 Architectures Software Developer's Manual (SDM), volume 2A,
//! "CPUID—CPU Identification", and the AMD64 Architecture Programmer's
//! Manual (APM), volume 3, appendix E "Obtaining Processor Information Via
//! the CPUID Instruction". Where both define a bit the same way, a
//! function reads it for every processor. A leaf only Intel defines is
//! read only for an Intel processor: on others it may be reserved or mean
//! something else.
//!
//! A leaf above the highest one the processor supports must not be
//! trusted: Intel processors answer it with the highest basic leaf's data.
//! So every function takes the register values of leaf 0 or leaf
//! 8000_0000h as well, and reads a leaf only if they say it exists. When
//! the processor states nothing, the functions return `false` or `None`.

use crate::Rate;

/// The four registers `CPUID` writes, for one leaf (and subleaf 0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Registers {
    /// EAX.
    pub eax: u32,
    /// EBX.
    pub ebx: u32,
    /// ECX.
    pub ecx: u32,
    /// EDX.
    pub edx: u32,
}

/// Who made the processor, from the vendor string of leaf 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// `GenuineIntel`.
    Intel,
    /// `AuthenticAMD`.
    Amd,
    /// Any other string, such as another maker's. A hypervisor normally
    /// passes on the processor's own string here.
    Other,
}

impl Vendor {
    /// Reads the vendor string, 12 characters in EBX, EDX, ECX in that
    /// order (SDM: leaf 0; APM: Fn0000_0000).
    pub fn decode(leaf_0: Registers) -> Vendor {
        let name = |text: &[u8; 12]| {
            let [a, b, c, d, e, f, g, h, i, j, k, l] = *text;
            (
                u32::from_le_bytes([a, b, c, d]),
                u32::from_le_bytes([e, f, g, h]),
                u32::from_le_bytes([i, j, k, l]),
            )
        };
        let found = (leaf_0.ebx, leaf_0.edx, leaf_0.ecx);
        if found == name(b"GenuineIntel") {
            Vendor::Intel
        } else if found == name(b"AuthenticAMD") {
            Vendor::Amd
        } else {
            Vendor::Other
        }
    }
}

/// Whether the processor has a time-stamp counter: leaf 1, EDX bit 4 (SDM:
/// "TSC"; APM: Fn0000_0001_EDX "TSC"). Every vendor. `false` if leaf 0
/// says leaf 1 does not exist.
pub fn present(leaf_0: Registers, leaf_1: Registers) -> bool {
    leaf_0.eax >= 1 && leaf_1.edx & 1 << 4 != 0
}

/// Whether the counter runs at a constant rate in every power and
/// frequency state, so it can measure time: leaf 8000_0007h, EDX bit 8
/// (SDM: "Invariant TSC available"; APM: Fn8000_0007_EDX "TscInvariant").
/// Every vendor. `false` if leaf 8000_0000h's EAX says leaf 8000_0007h
/// does not exist.
pub fn invariant(leaf_8000_0000: Registers, leaf_8000_0007: Registers) -> bool {
    leaf_8000_0000.eax >= 0x8000_0007 && leaf_8000_0007.edx & 1 << 8 != 0
}

/// The counter's ratio to the processor's crystal clock, and that clock,
/// as leaf 15h states them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrystalRatio {
    /// The ratio's numerator, EBX, above zero.
    pub numerator: u32,
    /// The ratio's denominator, EAX, above zero.
    pub denominator: u32,
    /// The crystal clock in hertz, ECX, if the processor states it.
    pub crystal_hz: Option<u32>,
}

impl CrystalRatio {
    /// The counter's rate, `crystal_hz * numerator / denominator` ticks a
    /// second, if the crystal clock is stated.
    pub fn rate(self) -> Option<Rate> {
        let ticks = u64::from(self.crystal_hz?).checked_mul(u64::from(self.numerator))?;
        Rate::new(ticks, self.denominator).ok()
    }
}

/// Leaf 15h, "Time Stamp Counter and Nominal Core Crystal Clock
/// Information" (SDM): EAX the denominator of the counter's ratio to the
/// crystal clock, EBX its numerator, ECX the crystal clock in hertz. Intel
/// only: `None` for another vendor, when leaf 0 says leaf 15h does not
/// exist, or when EAX or EBX is zero: the SDM says a zero EBX means the
/// ratio is not stated, and a zero EAX would be a zero denominator. A zero
/// ECX, the crystal clock not stated, gives a ratio
/// without a crystal, whose [`CrystalRatio::rate`] is `None`.
pub fn crystal_ratio(leaf_0: Registers, leaf_15: Registers) -> Option<CrystalRatio> {
    if Vendor::decode(leaf_0) != Vendor::Intel || leaf_0.eax < 0x15 {
        return None;
    }
    if leaf_15.eax == 0 || leaf_15.ebx == 0 {
        return None;
    }
    Some(CrystalRatio {
        numerator: leaf_15.ebx,
        denominator: leaf_15.eax,
        crystal_hz: (leaf_15.ecx != 0).then_some(leaf_15.ecx),
    })
}

/// The frequencies leaf 16h, "Processor Frequency Information Leaf",
/// states (SDM), each in MHz in bits 15:0 of its register. They are the
/// processor's nominal figures, not the counter's rate: the SDM says the
/// data is the processor's specification, not its actual frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frequencies {
    /// The base frequency, EAX, if stated.
    pub base_mhz: Option<u16>,
    /// The maximum frequency, EBX, if stated.
    pub max_mhz: Option<u16>,
    /// The bus or reference frequency, ECX, if stated.
    pub bus_mhz: Option<u16>,
}

/// Reads leaf 16h. Intel only: `None` for another vendor, when leaf 0 says
/// leaf 16h does not exist, or when all three frequencies are zero. A zero
/// frequency reads as not stated.
pub fn frequencies(leaf_0: Registers, leaf_16: Registers) -> Option<Frequencies> {
    if Vendor::decode(leaf_0) != Vendor::Intel || leaf_0.eax < 0x16 {
        return None;
    }
    let mhz = |value: u32| {
        let mhz = value as u16;
        (mhz != 0).then_some(mhz)
    };
    let found = Frequencies {
        base_mhz: mhz(leaf_16.eax),
        max_mhz: mhz(leaf_16.ebx),
        bus_mhz: mhz(leaf_16.ecx),
    };
    (found.base_mhz.is_some() || found.max_mhz.is_some() || found.bus_mhz.is_some())
        .then_some(found)
}

/// The counter's rate where the processor states it: leaf 15h with its
/// crystal clock (Intel only). `None` otherwise, and always on AMD
/// processors, which state no rate for the counter through `CPUID`; the
/// rate must then be measured against another clock with
/// [`crate::frequency`]. Leaf 16h's base frequency is not used, since it
/// is a nominal figure; [`frequencies`] reads it for a caller that wants a
/// cross-check.
pub fn stated_rate(leaf_0: Registers, leaf_15: Registers) -> Option<Rate> {
    crystal_ratio(leaf_0, leaf_15)?.rate()
}
