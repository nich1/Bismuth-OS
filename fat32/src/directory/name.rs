//! FAT32 File System Specification 1.03, “FAT Directory Structure” and
//! “Long File Name Implementation”. Only ASCII short names are supported.

use crate::Error;

pub(super) const MAX_UNITS: usize = 255;
const PER_SLOT: usize = 13;
const MAX_SLOTS: usize = MAX_UNITS.div_ceil(PER_SLOT);

pub(super) fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with([' ', '.'])
        && !name.chars().any(|c| {
            c < ' '
                || matches!(
                    c,
                    '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' | '\u{ffff}'
                )
        })
}

pub(super) fn short<'a>(slot: &[u8], out: &'a mut [u8; 12]) -> Result<&'a str, Error> {
    if slot[12] != 0 || slot[0] == 5 {
        return Err(Error::Unsupported);
    }
    let mut len = 0;
    for part in [&slot[..8], &slot[8..11]] {
        let end = part.iter().position(|b| *b == b' ').unwrap_or(part.len());
        if part[end..].iter().any(|b| *b != b' ') {
            return Err(Error::Name);
        }
        if end == 0 {
            if len == 0 {
                return Err(Error::Name);
            }
            break;
        }
        if len != 0 {
            out[len] = b'.';
            len += 1;
        }
        for &b in &part[..end] {
            if !b.is_ascii() || b.is_ascii_lowercase() {
                return Err(Error::Unsupported);
            }
            if !b.is_ascii_graphic() || b"\"*+,./:;<=>?[\\]|".contains(&b) {
                return Err(Error::Name);
            }
            out[len] = b;
            len += 1;
        }
    }
    str::from_utf8(&out[..len]).map_err(|_| Error::Name)
}

// Slots arrive in descending order. Keep the units until the short entry
// confirms the checksum, then decode once, including pairs across slots.
pub(super) struct Long {
    units: [u16; MAX_SLOTS * PER_SLOT],
    used: usize,
    remaining: u8,
    checksum: u8,
}

impl Long {
    pub(super) fn new() -> Self {
        Self {
            units: [0; MAX_SLOTS * PER_SLOT],
            used: 0,
            remaining: 0,
            checksum: 0,
        }
    }
    pub(super) fn idle(&self) -> Result<(), Error> {
        if self.used == 0 {
            Ok(())
        } else {
            Err(Error::Name)
        }
    }
    pub(super) fn push(&mut self, slot: &[u8]) -> Result<(), Error> {
        if slot[12] != 0 || slot[26..28] != [0, 0] {
            return Err(Error::Name);
        }
        if self.used == 0 {
            let count = slot[0] ^ 0x40;
            if !(1..=MAX_SLOTS as u8).contains(&count) {
                return Err(Error::Name);
            }
            self.used = usize::from(count) * PER_SLOT;
            self.remaining = count;
            self.checksum = slot[13];
        } else if slot[0] != self.remaining || slot[13] != self.checksum {
            return Err(Error::Name);
        }
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Name)?;
        let start = usize::from(self.remaining) * PER_SLOT;
        for (unit, i) in self.units[start..]
            .iter_mut()
            .zip([1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30])
        {
            *unit = u16::from_le_bytes([slot[i], slot[i + 1]]);
        }
        Ok(())
    }

    pub(super) fn finish<'a>(
        &mut self,
        slot: &[u8],
        alias: &'a str,
        out: &'a mut [u8; MAX_UNITS * 3],
    ) -> Result<&'a str, Error> {
        if self.used == 0 {
            return Ok(alias);
        }
        let sum = slot[..11]
            .iter()
            .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b));
        if self.remaining != 0 || sum != self.checksum {
            return Err(Error::Name);
        }
        let units = &self.units[..self.used];
        let end = units.iter().position(|u| *u == 0).unwrap_or(self.used);
        // An exact multiple of 13 must not carry an extra terminator slot.
        if end <= self.used - PER_SLOT
            || end > MAX_UNITS
            || units
                .get(end + 1..)
                .is_some_and(|pad| pad.iter().any(|u| *u != 0xffff))
        {
            return Err(Error::Name);
        }
        let mut len = 0;
        for c in char::decode_utf16(units[..end].iter().copied()) {
            len += c
                .map_err(|_| Error::Name)?
                .encode_utf8(&mut out[len..])
                .len();
        }
        let name = str::from_utf8(&out[..len]).map_err(|_| Error::Name)?;
        if !valid_component(name) {
            return Err(Error::Name);
        }
        self.used = 0;
        Ok(name)
    }
}
