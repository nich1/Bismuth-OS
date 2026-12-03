//! Exercise the boot stage's firmware calls with two stand-in protocol services.
use super::*;
use crate::display::Found;
use std::cell::RefCell;

#[derive(Default)]
struct Calls {
    console_info_size: Option<usize>,
    console_gop: *mut c_void,
    global_gop: *mut c_void,
    open_status: Status,
    open_null: bool,
    locate_status: Status,
    locate_null: bool,
    opened: Vec<(usize, bool, usize, usize, u32)>,
    located: Vec<(bool, usize)>,
}

thread_local! { static CALLS: RefCell<Calls> = RefCell::default(); }

fn is_gop(guid: *const Guid) -> bool {
    // SAFETY: the adapter passes a pointer to its protocol GUID, or null.
    let guid = unsafe { guid.as_ref() };
    matches!(
        guid,
        Some(Guid(
            0x9042_a9de,
            0x23dc,
            0x4a38,
            [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a]
        ))
    )
}

unsafe extern "efiapi" fn open(
    handle: Handle,
    guid: *const Guid,
    out: *mut *mut c_void,
    agent: Handle,
    controller: Handle,
    attributes: u32,
) -> Status {
    CALLS.with_borrow_mut(|calls| {
        calls.opened.push((
            handle as usize,
            is_gop(guid),
            agent as usize,
            controller as usize,
            attributes,
        ));
        if !calls.open_null {
            // SAFETY: the adapter supplies its out pointer; find keeps the console GOP live.
            unsafe { out.write(calls.console_gop) };
        }
        calls.open_status
    })
}

unsafe extern "efiapi" fn locate(
    guid: *const Guid,
    registration: *mut c_void,
    out: *mut *mut c_void,
) -> Status {
    CALLS.with_borrow_mut(|calls| {
        calls.located.push((is_gop(guid), registration as usize));
        if !calls.locate_null {
            // SAFETY: the adapter supplies its out pointer; find keeps the global GOP live.
            unsafe { out.write(calls.global_gop) };
        }
        calls.locate_status
    })
}

const IMAGE: usize = 1;
const CONSOLE: usize = 2;

// The records returned by our firmware (UEFI 2.10, section 12.9.2).
#[repr(C)]
struct Gop {
    functions: [usize; 3],
    mode: *const Mode,
}
#[repr(C)]
struct Mode {
    max: u32,
    current: u32,
    info: *const [u32; 9],
    info_size: usize,
    framebuffer: u64,
    size: usize,
}
const CONSOLE_FB: u64 = 0xa0000;
const GLOBAL_FB: u64 = 0xb0000;

fn find(console: usize, has_open: bool, has_locate: bool, mut calls: Calls) -> (Found, Calls) {
    let info = [0, 640, 480, 0, 0, 0, 0, 0, 640];
    let global_mode = Mode {
        max: 1,
        current: 0,
        info: &raw const info,
        info_size: 36,
        framebuffer: GLOBAL_FB,
        size: 640 * 480 * 4,
    };
    let console_mode = Mode {
        info_size: calls.console_info_size.unwrap_or(0),
        framebuffer: CONSOLE_FB,
        ..global_mode
    };
    let mut console_gop = Gop {
        functions: [0; 3],
        mode: if calls.console_info_size.is_some() {
            &raw const console_mode
        } else {
            ptr::null()
        },
    };
    let mut global_gop = Gop {
        functions: [0; 3],
        mode: &raw const global_mode,
    };
    calls.console_gop = (&raw mut console_gop).cast();
    calls.global_gop = (&raw mut global_gop).cast();
    CALLS.set(calls);
    // SAFETY: all fields are integers, raw pointers, or optional function pointers.
    // Their zero values form empty tables with absent services.
    let (mut boot, mut system): (Table, SystemTable) = unsafe { core::mem::zeroed() };
    boot.header.signature = SIGNATURE;
    boot.open_protocol = has_open.then_some(open);
    boot.locate_protocol = has_locate.then_some(locate);
    system.header.signature = super::super::SYSTEM_TABLE_SIGNATURE;
    system.boot_services = &raw mut boot;
    system.console_out_handle = console as Handle;
    // SAFETY: both stand-in tables and their services stay live through find_display.
    // The stand-in services only record the opaque handle values.
    let services =
        unsafe { BootServices::from_system_table(IMAGE as Handle, &raw mut system) }.unwrap();
    let found = super::super::find_display(&services);
    (found, CALLS.take())
}

#[test]
fn console_gop_supplies_its_own_framebuffer() {
    let (found, calls) = find(
        CONSOLE,
        true,
        true,
        Calls {
            console_info_size: Some(36),
            ..Calls::default()
        },
    );
    assert!(matches!(found, Found::Shown { reported, .. } if reported.frame_buffer == CONSOLE_FB));
    assert_eq!(calls.opened, [(CONSOLE, true, IMAGE, 0, 2)]);
    assert!(calls.located.is_empty());
}

#[test]
fn selected_console_with_short_mode_information_is_refused() {
    let (found, calls) = find(
        CONSOLE,
        true,
        true,
        Calls {
            console_info_size: Some(35),
            ..Calls::default()
        },
    );
    assert_eq!(found, Found::NoInformation(35));
    assert_eq!(calls.opened, [(CONSOLE, true, IMAGE, 0, 2)]);
    assert!(calls.located.is_empty());
}

#[test]
fn selected_console_mode_refusal_never_locates_another_gop() {
    let (found, calls) = find(CONSOLE, true, true, Calls::default());
    assert_eq!(found, Found::NoMode);
    assert_eq!(calls.opened, [(CONSOLE, true, IMAGE, 0, 2)]);
    assert!(calls.located.is_empty());
}

#[test]
fn unavailable_console_uses_global_gop_once() {
    for (console, has_open, status, null, opens) in [
        (0, true, 0, false, 0),
        (CONSOLE, false, 0, false, 0),
        (CONSOLE, true, 7, false, 1),
        (CONSOLE, true, 0, true, 1),
    ] {
        let (found, calls) = find(
            console,
            has_open,
            true,
            Calls {
                open_status: status,
                open_null: null,
                ..Calls::default()
            },
        );
        assert!(
            matches!(found, Found::Shown { reported, .. } if reported.frame_buffer == GLOBAL_FB)
        );
        assert_eq!(calls.opened.len(), opens);
        assert_eq!(calls.located, [(true, 0)]);
    }
}

#[test]
fn unavailable_console_preserves_the_global_failure() {
    for (has_locate, status, null, expected) in [
        (true, 19, false, Some(19)),
        (true, 0, true, None),
        (false, 0, false, None),
    ] {
        let (found, calls) = find(
            CONSOLE,
            true,
            has_locate,
            Calls {
                open_status: 7,
                locate_status: status,
                locate_null: null,
                ..Calls::default()
            },
        );
        assert_eq!(found, Found::NoProtocol(expected));
        assert_eq!(calls.opened, [(CONSOLE, true, IMAGE, 0, 2)]);
        assert_eq!(calls.located.len(), usize::from(has_locate));
    }
}
