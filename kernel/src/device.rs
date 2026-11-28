//! The only place a device's registers become usable: [`map`] maps a
//! physical range that is not memory the map covers into the device area
//! (`space`), and [`Registers`], which only [`map`] makes, reads them. As
//! `physical` is for memory, this is for devices: no other code turns a
//! device's address into one it can touch.
//!
//! Device mappings are never unmapped, and their addresses never reused
//! (`space::DeviceArea`).

use bismuth_handoff::Region;
use bismuth_paging::Caching;

use crate::physical::OwnTables;
use crate::space::{self, DeviceArea, DeviceError, Planned};

/// A device's registers, mapped uncached into the device area: from
/// `address` for `length` bytes, exactly the bytes the caller asked for
/// (the pages mapped around them reach further, but are not the caller's
/// to read).
pub struct Registers {
    address: u64,
    length: u64,
    planned: Planned,
}

impl Registers {
    /// Where the first byte asked for is mapped.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Where the pages went and what they map.
    pub fn planned(&self) -> &Planned {
        &self.planned
    }

    /// The 32-bit register `offset` bytes from [`Registers::address`], read
    /// with one aligned volatile load, or refused as [`space::register_at`]
    /// says: [`DeviceError::Register`] unless the four bytes lie wholly
    /// inside the bytes asked for, [`DeviceError::Unaligned`] unless their
    /// address is a multiple of 4.
    ///
    /// # Safety
    ///
    /// The four bytes must be a register of the device that may be read
    /// whole, as one 32-bit load, and reading it must have no effect on the
    /// device the caller has not accounted for (some registers change state
    /// when read). Nothing else may be driving the device meanwhile.
    pub unsafe fn read_u32(&self, offset: u64) -> Result<u32, DeviceError> {
        let at = space::register_at(self.address, self.length, offset)?;
        // SAFETY: `register_at` accepted `at`, so its four bytes lie wholly
        // inside the `length` bytes `map` was asked for from `address`,
        // which lie inside the pages it mapped, present, readable and
        // uncached, at addresses of the device area nothing else uses (each
        // handed out once, never unmapped); and `at` itself is a multiple
        // of 4, as `read_volatile` requires of a `*const u32`, whatever byte
        // the range started on. Volatile, so the load is made exactly once
        // and not merged or moved; by the contract the read is the
        // caller's to make.
        Ok(unsafe { (at as *const u32).read_volatile() })
    }
}

/// Maps the `length` bytes of device memory from physical address `start`
/// under the kernel's top-level table `root`, through `tables`: at the next
/// addresses of `area`, rounded out to whole pages, readable and writable,
/// never executable, uncached. Refused, before anything changes, as
/// [`space::plan`] says; once accepted, the addresses are the mapping's for
/// good, even if mapping then fails part way (`space::commit`).
///
/// No translation needs flushing: every entry written was not present, and
/// the processor caches no translation from an entry that is not present,
/// so the first access walks the tables as written (SDM vol. 3A ch. 4,
/// "Invalidation of TLBs and Paging-Structure Caches", "Optional
/// Invalidation").
pub fn map<R: Iterator<Item = Region> + Clone>(
    tables: &mut OwnTables<'_, '_, R>,
    root: u64,
    area: &mut DeviceArea,
    regions: R,
    reach: u64,
    start: u64,
    length: u64,
) -> Result<Registers, DeviceError> {
    let planned = space::plan(area, regions, reach, start, length)?;
    space::commit(area, &planned);
    let mapped = bismuth_paging::map_with_caching(
        tables,
        root,
        planned.virtual_start,
        planned.physical_start,
        planned.length,
        space::DEVICE_PERMISSIONS,
        Caching::Uncached,
    );
    if let Some(at) = tables.refused {
        return Err(DeviceError::NotLent(at));
    }
    match mapped {
        Ok(()) => {}
        Err(bismuth_paging::Error::OutOfFrames) => return Err(DeviceError::NoFrame),
        Err(_) => return Err(DeviceError::Refused(planned.virtual_start)),
    }
    Ok(Registers {
        address: planned.address,
        length,
        planned,
    })
}
