//! logind's PrepareForSleep signal, through libsystemd's sd-bus, so the
//! screen can be blanked before a suspend: the display keeps its last
//! frame while suspended and shows it again on resume.
//!
//! A sleep delay inhibitor makes logind wait (up to InhibitDelayMaxSec,
//! 5 s by default) until we release it, i.e. until the black frame is
//! on screen.

use std::{
    cell::RefCell,
    ffi::{CStr, c_char, c_int, c_void},
    io,
    os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    ptr,
    rc::Rc,
};

#[repr(C)]
struct BusError {
    name: *const c_char,
    message: *const c_char,
    need_free: c_int,
}

type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut BusError) -> c_int;

#[link(name = "systemd")]
unsafe extern "C" {
    fn sd_bus_open_system(bus: *mut *mut c_void) -> c_int;
    fn sd_bus_flush_close_unref(bus: *mut c_void) -> *mut c_void;
    fn sd_bus_get_fd(bus: *mut c_void) -> c_int;
    fn sd_bus_process(bus: *mut c_void, msg: *mut *mut c_void) -> c_int;
    fn sd_bus_match_signal(
        bus: *mut c_void,
        slot: *mut *mut c_void,
        sender: *const c_char,
        path: *const c_char,
        interface: *const c_char,
        member: *const c_char,
        callback: Handler,
        userdata: *mut c_void,
    ) -> c_int;
    fn sd_bus_call_method(
        bus: *mut c_void,
        destination: *const c_char,
        path: *const c_char,
        interface: *const c_char,
        member: *const c_char,
        error: *mut BusError,
        reply: *mut *mut c_void,
        types: *const c_char,
        ...
    ) -> c_int;
    fn sd_bus_message_read(msg: *mut c_void, types: *const c_char, ...) -> c_int;
    fn sd_bus_message_unref(msg: *mut c_void) -> *mut c_void;
    fn sd_bus_error_free(error: *mut BusError);
}

const LOGIN1: &CStr = c"org.freedesktop.login1";
const PATH: &CStr = c"/org/freedesktop/login1";
const MANAGER: &CStr = c"org.freedesktop.login1.Manager";

pub struct Logind {
    bus: *mut c_void,
    fd: RawFd,
    /// PrepareForSleep values received since the last `events`; heap-allocated
    /// behind a raw pointer so moving `Logind` never invalidates the pointer
    /// registered with `sd_bus_match_signal`.
    pending: *mut RefCell<Vec<bool>>,
    inhibitor: RefCell<Option<OwnedFd>>,
}

/// Owned handle to the bus fd for `calloop`. Keeps `Logind` (and its bus fd)
/// alive until the event loop deregisters and drops the source.
pub struct BusFd(Rc<Logind>);

impl AsFd for BusFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: `self.0` keeps `self.0.bus` (and therefore `self.0.fd`) open
        // for at least as long as `BusFd` is alive.
        unsafe { BorrowedFd::borrow_raw(self.0.fd) }
    }
}

impl Logind {
    pub fn connect() -> Result<Rc<Logind>, String> {
        let mut bus = ptr::null_mut();
        // SAFETY: plain sd-bus calls; `pending` is heap-allocated via
        // `Box::into_raw` and freed in `Drop` after the bus is closed.
        unsafe {
            let rc = sd_bus_open_system(&mut bus);
            if rc < 0 {
                return Err(format!("system bus: {}", io::Error::from_raw_os_error(-rc)));
            }
            let fd = sd_bus_get_fd(bus);
            if fd < 0 {
                sd_bus_flush_close_unref(bus);
                return Err(format!("system bus fd: {}", io::Error::from_raw_os_error(-fd)));
            }
            let pending = Box::into_raw(Box::new(RefCell::new(Vec::new())));
            let logind = Rc::new(Logind { bus, fd, pending, inhibitor: RefCell::new(None) });
            let rc = sd_bus_match_signal(
                bus,
                ptr::null_mut(),
                LOGIN1.as_ptr(),
                PATH.as_ptr(),
                MANAGER.as_ptr(),
                c"PrepareForSleep".as_ptr(),
                on_prepare_for_sleep,
                pending.cast(),
            );
            if rc < 0 {
                return Err(format!("PrepareForSleep: {}", io::Error::from_raw_os_error(-rc)));
            }
            logind.inhibit();
            Ok(logind)
        }
    }

    /// For the event loop: readable when there is something to `events`.
    pub fn source(self: &Rc<Self>) -> BusFd {
        BusFd(Rc::clone(self))
    }

    /// Reads the bus; returns PrepareForSleep values (true: about to
    /// sleep, false: resumed) in order, or an error if the bus disconnected.
    pub fn events(&self) -> Result<Vec<bool>, io::Error> {
        // SAFETY: the bus is open; the handler only touches `pending`.
        loop {
            let rc = unsafe { sd_bus_process(self.bus, ptr::null_mut()) };
            if rc < 0 {
                return Err(io::Error::from_raw_os_error(-rc));
            }
            if rc == 0 {
                break;
            }
        }
        // SAFETY: `pending` is valid until `Drop`; no callback runs concurrently.
        Ok(unsafe { (*self.pending).take() })
    }

    /// Takes a sleep delay inhibitor, unless held already.
    pub fn inhibit(&self) {
        if self.inhibitor.borrow().is_some() {
            return;
        }
        let mut error = BusError { name: ptr::null(), message: ptr::null(), need_free: 0 };
        let mut reply = ptr::null_mut();
        // SAFETY: the "ssss" arguments are NUL-terminated strings; the fd
        // read from the reply belongs to it, so it is duplicated first.
        unsafe {
            let rc = sd_bus_call_method(
                self.bus,
                LOGIN1.as_ptr(),
                PATH.as_ptr(),
                MANAGER.as_ptr(),
                c"Inhibit".as_ptr(),
                &mut error,
                &mut reply,
                c"ssss".as_ptr(),
                c"sleep".as_ptr(),
                c"foonlock".as_ptr(),
                c"Blanking the screen before suspend".as_ptr(),
                c"delay".as_ptr(),
            );
            if rc < 0 {
                let msg = if error.message.is_null() { String::new() } else { CStr::from_ptr(error.message).to_string_lossy().into_owned() };
                eprintln!("foonlock: logind Inhibit: {msg}");
                sd_bus_error_free(&mut error);
                return;
            }
            let mut fd: c_int = -1;
            if sd_bus_message_read(reply, c"h".as_ptr(), &mut fd as *mut c_int) >= 0 && fd >= 0 {
                let dup = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
                if dup >= 0 {
                    *self.inhibitor.borrow_mut() = Some(OwnedFd::from_raw_fd(dup));
                }
            }
            sd_bus_message_unref(reply);
        }
    }

    /// Lets the suspend go ahead.
    pub fn release(&self) {
        *self.inhibitor.borrow_mut() = None;
    }
}

impl Drop for Logind {
    fn drop(&mut self) {
        // SAFETY: close the bus first so `on_prepare_for_sleep` cannot be
        // invoked after `pending` is freed.
        unsafe {
            sd_bus_flush_close_unref(self.bus);
            drop(Box::from_raw(self.pending));
        }
    }
}

extern "C" fn on_prepare_for_sleep(msg: *mut c_void, userdata: *mut c_void, _: *mut BusError) -> c_int {
    let mut sleeping: c_int = 0;
    // SAFETY: userdata is Logind::pending; "b" reads into an int.
    unsafe {
        if sd_bus_message_read(msg, c"b".as_ptr(), &mut sleeping as *mut c_int) >= 0
            && let Ok(mut pending) = (*userdata.cast::<RefCell<Vec<bool>>>()).try_borrow_mut()
        {
            pending.push(sleeping != 0);
        }
    }
    0
}
