//! Reading a whole file from the device this program was loaded from. UEFI
//! specification 2.10, section 9.1 (Loaded Image Protocol), section 13.4
//! (Simple File System Protocol) and section 13.5 (File Protocol).

use core::ffi::c_void;
use core::ptr::{self, NonNull};

use super::{BootServices, Guid, Handle, SUCCESS, Status, SystemTable};
use crate::report::{Failure, Step};

/// Retains the file-reading step when a protocol lookup fails.
fn protocol_error(step: Step, status: Option<Status>) -> Failure {
    match status {
        Some(status) => Failure::Firmware(step, status),
        None => Failure::NoInterface(step),
    }
}

#[cfg(test)]
#[test]
fn file_protocol_errors_keep_the_step_and_firmware_status() {
    for step in [Step::LoadedImage, Step::FileSystem] {
        assert_eq!(protocol_error(step, Some(7)), Failure::Firmware(step, 7));
        assert_eq!(protocol_error(step, None), Failure::NoInterface(step));
    }
}

#[cfg(test)]
#[test]
fn read_exact_reports_progress_when_the_next_read_reaches_eof() {
    std::thread_local! {
        static REQUESTS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Returns one byte on the first call and then reports EOF.
    ///
    /// # Safety
    /// The caller supplies a writable byte count and a destination
    /// with room for that many bytes, as required by the file protocol.
    unsafe extern "efiapi" fn read(
        _this: *mut Protocol,
        size: *mut usize,
        buffer: *mut c_void,
    ) -> Status {
        // SAFETY: read_exact supplies its local count for this entire call.
        let wanted = unsafe { &mut *size };
        let call = REQUESTS.with_borrow_mut(|requests| {
            requests.push(*wanted);
            requests.len()
        });
        if call > 2 {
            // End an unexpected retry even if the reader ignored the EOF.
            return NOT_FOUND;
        }
        if call == 1 && *wanted > 0 {
            // SAFETY: the caller provided room for at least one byte.
            unsafe { buffer.cast::<u8>().write(0xAB) };
            *wanted = 1;
        } else {
            *wanted = 0;
        }
        SUCCESS
    }

    let mut protocol = Protocol {
        revision: 0,
        open: None,
        close: None,
        _delete: 0,
        read: Some(read),
        _write: 0,
        get_position: None,
        set_position: None,
    };
    // The protocol and destination both outlive the File, including its drop.
    let mut bytes = [0xEE; 3];
    let file = File(NonNull::from(&mut protocol));
    let buffer = NonNull::from(&mut bytes).cast();
    // SAFETY: buffer points to the entire writable array for this call.
    let result = unsafe { file.read_exact(buffer, bytes.len()) };
    assert_eq!(REQUESTS.take(), [3, 2]);
    assert_eq!(result, Err(Failure::ShortRead { read: 1, size: 3 }));
    assert_eq!(bytes, [0xAB, 0xEE, 0xEE]);
}

/// `EFI_LOADED_IMAGE_PROTOCOL_GUID`, section 9.1.
const LOADED_IMAGE: Guid = Guid(
    0x5B1B_31A1,
    0x9562,
    0x11D2,
    [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

/// `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID`, section 13.4.
const SIMPLE_FILE_SYSTEM: Guid = Guid(
    0x964E_5B22,
    0x6459,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

/// `EFI_NOT_FOUND`, appendix D: error code 14 with the top bit set.
const NOT_FOUND: Status = (1 << (usize::BITS - 1)) | 14;

/// `EFI_FILE_MODE_READ`, section 13.5, `Open()`.
const MODE_READ: u64 = 0x1;

/// The position `SetPosition()` takes to mean the end of the file (section
/// 13.5).
const END_OF_FILE: u64 = u64::MAX;

/// The start of `EFI_LOADED_IMAGE_PROTOCOL` (section 9.1), up to the device
/// the image was loaded from.
#[repr(C)]
struct LoadedImage {
    revision: u32,
    parent_handle: Handle,
    system_table: *mut SystemTable,
    device_handle: Handle,
}

/// `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` (section 13.4).
#[repr(C)]
struct SimpleFileSystem {
    revision: u64,
    open_volume: Option<
        unsafe extern "efiapi" fn(this: *mut SimpleFileSystem, root: *mut *mut Protocol) -> Status,
    >,
}

/// The start of `EFI_FILE_PROTOCOL` (section 13.5), up to `SetPosition()`.
/// `Delete()` and `Write()` are not called, so they are plain words.
#[repr(C)]
struct Protocol {
    revision: u64,
    open: Option<
        unsafe extern "efiapi" fn(
            this: *mut Protocol,
            new_handle: *mut *mut Protocol,
            file_name: *const u16,
            open_mode: u64,
            attributes: u64,
        ) -> Status,
    >,
    close: Option<unsafe extern "efiapi" fn(this: *mut Protocol) -> Status>,
    _delete: usize,
    read: Option<
        unsafe extern "efiapi" fn(
            this: *mut Protocol,
            buffer_size: *mut usize,
            buffer: *mut c_void,
        ) -> Status,
    >,
    _write: usize,
    get_position:
        Option<unsafe extern "efiapi" fn(this: *mut Protocol, position: *mut u64) -> Status>,
    set_position: Option<unsafe extern "efiapi" fn(this: *mut Protocol, position: u64) -> Status>,
}

/// A file path as the firmware takes it: UCS-2, zero-terminated, `N` units
/// including the zero. Folders are separated by `\`.
pub struct FilePath<const N: usize>([u16; N]);

impl<const N: usize> FilePath<N> {
    /// Converts an ASCII path. Used in a `const`, a wrong `N` or a character
    /// outside ASCII stops the build.
    pub const fn new(ascii: &str) -> Self {
        let bytes = ascii.as_bytes();
        assert!(bytes.len() + 1 == N, "N must be the length plus one");
        let mut units = [0u16; N];
        let mut i = 0;
        while i < bytes.len() {
            assert!(
                bytes[i].is_ascii() && bytes[i] != 0,
                "the path must be ASCII"
            );
            units[i] = bytes[i] as u16;
            i += 1;
        }
        FilePath(units)
    }
}

/// An open file or folder, closed when dropped.
struct File(NonNull<Protocol>);

impl File {
    fn protocol(&self) -> &Protocol {
        // SAFETY: the firmware handed this pointer back from a successful
        // open, and it stays valid until `Close()`, which only `drop` calls.
        unsafe { self.0.as_ref() }
    }

    /// Opens `path` for reading, relative to this folder.
    fn open<const N: usize>(&self, path: &FilePath<N>) -> Result<File, Failure> {
        let open = self
            .protocol()
            .open
            .ok_or(Failure::NoInterface(Step::Open))?;
        let mut new = ptr::null_mut();
        // SAFETY: `open` belongs to this open file; `path` is zero-terminated
        // by construction and `new` is a valid place for the result.
        let status = unsafe { open(self.0.as_ptr(), &mut new, path.0.as_ptr(), MODE_READ, 0) };
        match status {
            SUCCESS => NonNull::new(new)
                .map(File)
                .ok_or(Failure::NoInterface(Step::Open)),
            NOT_FOUND => Err(Failure::Missing),
            other => Err(Failure::Firmware(Step::Open, other)),
        }
    }

    /// Moves to `position`. A folder refuses any position but zero.
    fn set_position(&self, position: u64) -> Result<(), Failure> {
        let set = self
            .protocol()
            .set_position
            .ok_or(Failure::NoInterface(Step::Size))?;
        // SAFETY: `set` belongs to this open file and takes it by value.
        match unsafe { set(self.0.as_ptr(), position) } {
            SUCCESS => Ok(()),
            status => Err(Failure::Firmware(Step::Size, status)),
        }
    }

    /// The file's size: the position at its end. Leaves the position at the
    /// start.
    fn size(&self) -> Result<u64, Failure> {
        self.set_position(END_OF_FILE)?;
        let get = self
            .protocol()
            .get_position
            .ok_or(Failure::NoInterface(Step::Size))?;
        let mut position = 0;
        // SAFETY: `get` belongs to this open file; `position` is a valid
        // place for the result.
        let status = unsafe { get(self.0.as_ptr(), &mut position) };
        if status != SUCCESS {
            return Err(Failure::Firmware(Step::Size, status));
        }
        self.set_position(0)?;
        Ok(position)
    }

    /// Reads exactly `size` bytes from the start of the file into `buffer`.
    ///
    /// Every call must return at least one byte and no more than asked, so
    /// the loop ends after at most `size` calls.
    ///
    /// # Safety
    ///
    /// `buffer` must be valid for writing `size` bytes.
    unsafe fn read_exact(&self, buffer: NonNull<u8>, size: usize) -> Result<(), Failure> {
        let read = self
            .protocol()
            .read
            .ok_or(Failure::NoInterface(Step::Read))?;
        let mut done = 0;
        while done < size {
            let wanted = size - done;
            let mut got = wanted;
            // SAFETY: `read` belongs to this open file. `done < size`, so the
            // destination lies inside `buffer`, which by this function's
            // contract has room for the `wanted` bytes left.
            let status =
                unsafe { read(self.0.as_ptr(), &mut got, buffer.as_ptr().add(done).cast()) };
            if status != SUCCESS {
                return Err(Failure::Firmware(Step::Read, status));
            }
            if got == 0 || got > wanted {
                return Err(Failure::ShortRead {
                    read: done as u64,
                    size: size as u64,
                });
            }
            done += got;
        }
        Ok(())
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if let Some(close) = self.protocol().close {
            // SAFETY: `close` belongs to this open file, which is not used
            // again. `Close()` always returns success (section 13.5), so the
            // status is not checked.
            let _ = unsafe { close(self.0.as_ptr()) };
        }
    }
}

impl BootServices {
    /// Reads the whole file at `path` on the device this program was loaded
    /// from into memory that is never freed.
    ///
    /// Fails without allocating if the file is missing, empty, or larger
    /// than `limit` bytes.
    pub fn read_file<const N: usize>(
        &self,
        path: &FilePath<N>,
        limit: u64,
    ) -> Result<&'static [u8], Failure> {
        // SAFETY: the GUID names the Loaded Image Protocol, whose interface
        // starts with `LoadedImage` (section 9.1).
        let image = unsafe {
            self.protocol::<LoadedImage>(self.image(), &LOADED_IMAGE)
                .map_err(|status| protocol_error(Step::LoadedImage, status))?
        };
        // SAFETY: the firmware keeps this program's loaded image interface
        // valid while the program runs.
        let device = unsafe { image.as_ref() }.device_handle;
        if device.is_null() {
            return Err(Failure::NoInterface(Step::LoadedImage));
        }
        // SAFETY: the GUID names the Simple File System Protocol, whose
        // interface is `SimpleFileSystem` (section 13.4).
        let file_system = unsafe {
            self.protocol::<SimpleFileSystem>(device, &SIMPLE_FILE_SYSTEM)
                .map_err(|status| protocol_error(Step::FileSystem, status))?
        };
        let root = open_volume(file_system)?;
        let file = root.open(path)?;
        let size = file.size()?;
        let too_large = Failure::TooLarge { size, limit };
        if size == 0 {
            return Err(Failure::Empty);
        }
        if size > limit {
            return Err(too_large);
        }
        let size = usize::try_from(size).map_err(|_| too_large)?;
        let buffer = self.allocate(size)?;
        // SAFETY: `allocate` returned `size` bytes of memory for us alone.
        unsafe { file.read_exact(buffer, size)? };
        // SAFETY: all `size` bytes were written by the read. The memory is
        // never freed and nothing else refers to it, so it may be shared for
        // the rest of the program.
        Ok(unsafe { core::slice::from_raw_parts(buffer.as_ptr(), size) })
    }
}

/// Opens the root folder of `file_system`.
fn open_volume(file_system: NonNull<SimpleFileSystem>) -> Result<File, Failure> {
    // SAFETY: the firmware's file system interface stays valid while boot
    // services run.
    let interface = unsafe { file_system.as_ref() };
    let open_volume = interface
        .open_volume
        .ok_or(Failure::NoInterface(Step::OpenVolume))?;
    let mut root = ptr::null_mut();
    // SAFETY: `open_volume` belongs to this interface; `root` is a valid
    // place for the result (section 13.4).
    let status = unsafe { open_volume(file_system.as_ptr(), &mut root) };
    if status != SUCCESS {
        return Err(Failure::Firmware(Step::OpenVolume, status));
    }
    NonNull::new(root)
        .map(File)
        .ok_or(Failure::NoInterface(Step::OpenVolume))
}

#[cfg(test)]
#[test]
fn finding_the_file_size_reports_a_failed_rewind() {
    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Set(u64),
        Get,
    }
    std::thread_local! {
        static CALLS: std::cell::RefCell<Vec<Call>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    const DEVICE_ERROR: Status = (1 << (usize::BITS - 1)) | 7;

    extern "efiapi" fn set(_: *mut Protocol, position: u64) -> Status {
        CALLS.with_borrow_mut(|calls| calls.push(Call::Set(position)));
        if position == 0 { DEVICE_ERROR } else { SUCCESS }
    }

    /// # Safety
    /// The caller must provide a writable, aligned u64 at position.
    unsafe extern "efiapi" fn get(_: *mut Protocol, position: *mut u64) -> Status {
        CALLS.with_borrow_mut(|calls| calls.push(Call::Get));
        // SAFETY: File::size passes its local position by mutable reference.
        unsafe { position.write(23) };
        SUCCESS
    }

    let mut protocol = Protocol {
        revision: 0,
        open: None,
        close: None,
        _delete: 0,
        read: None,
        _write: 0,
        get_position: Some(get),
        set_position: Some(set),
    };
    let file = File(NonNull::from(&mut protocol));
    assert_eq!(
        file.size(),
        Err(Failure::Firmware(Step::Size, DEVICE_ERROR))
    );
    assert_eq!(CALLS.take(), [Call::Set(u64::MAX), Call::Get, Call::Set(0)]);
}

#[cfg(test)]
#[test]
fn a_failed_read_after_one_byte_keeps_the_error_and_closes_the_file() {
    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Read(*mut Protocol, usize, *mut c_void),
        Close(*mut Protocol),
    }
    std::thread_local! {
        static CALLS: std::cell::RefCell<Vec<Call>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    const DEVICE_ERROR: Status = (1 << (usize::BITS - 1)) | 7;

    /// # Safety
    /// The caller supplies a writable count and a destination with room
    /// for that many bytes, as required by the file protocol.
    unsafe extern "efiapi" fn read(
        file: *mut Protocol,
        size: *mut usize,
        buffer: *mut c_void,
    ) -> Status {
        // SAFETY: read_exact passes its local count by mutable reference.
        let count = unsafe { &mut *size };
        let call = CALLS.with_borrow_mut(|calls| {
            calls.push(Call::Read(file, *count, buffer));
            calls.len()
        });
        if call == 1 && *count > 0 {
            // SAFETY: the request has room for the single byte returned.
            unsafe { buffer.cast::<u8>().write(0xAB) };
            *count = 1;
            return SUCCESS;
        }
        *count = 0;
        // A retry must not look like the original failure.
        if call == 2 { DEVICE_ERROR } else { NOT_FOUND }
    }

    extern "efiapi" fn close(file: *mut Protocol) -> Status {
        CALLS.with_borrow_mut(|calls| calls.push(Call::Close(file)));
        SUCCESS
    }

    let mut protocol = Protocol {
        revision: 0,
        open: None,
        close: Some(close),
        _delete: 0,
        read: Some(read),
        _write: 0,
        get_position: None,
        set_position: None,
    };
    let mut bytes = [0xEE_u8; 3];
    let buffer = NonNull::from(&mut bytes).cast::<u8>();
    let handle = NonNull::from(&mut protocol);
    let file = File(handle);
    // SAFETY: buffer points to the entire writable array for this call.
    let result = unsafe { file.read_exact(buffer, bytes.len()) };
    drop(file);

    let start = buffer.as_ptr();
    assert_eq!(
        CALLS.take(),
        [
            Call::Read(handle.as_ptr(), 3, start.cast()),
            Call::Read(handle.as_ptr(), 2, start.wrapping_add(1).cast()),
            Call::Close(handle.as_ptr()),
        ]
    );
    assert_eq!(result, Err(Failure::Firmware(Step::Read, DEVICE_ERROR)));
    assert_eq!(bytes, [0xAB, 0xEE, 0xEE]);
}
