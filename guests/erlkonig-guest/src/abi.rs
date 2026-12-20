//! The C side of a guest: the nine ABI v2 symbols, written once.
//!
//! [`export_faculty!`](crate::export_faculty) is the whole of what a guest
//! crate declares. Return codes and buffer ownership are the contract on
//! `LoadedLeanFaculty::call_host` in `erlkonig-core`.

use std::ffi::{c_char, c_int, c_void, CStr};

use crate::{Host, HostFreeCb, HostOpCb, Outcome};

pub const ABI_VERSION: u32 = 2;
const KIND_UNKNOWN: c_int = 0;
const KIND_HOST_BYTES: c_int = 3;
const OK: c_int = 0;
const BAD_CALL: c_int = -1;
const UNKNOWN_EXPORT: c_int = -2;
const NO_MEMORY: c_int = -3;
const GUEST_ERROR: c_int = -4;
const GUEST_PANIC: c_int = -5;

extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

/// One exported tool: its symbol, and what it does with its host.
pub type Export = (&'static str, fn(&Host) -> Result<String, String>);

unsafe fn find(exports: &[Export], name: *const c_char) -> Option<Export> {
    if name.is_null() {
        return None;
    }
    let name = CStr::from_ptr(name).to_bytes();
    exports
        .iter()
        .find(|(symbol, _)| symbol.as_bytes() == name)
        .copied()
}

/// # Safety
/// `name` is null or a C string.
pub unsafe fn export_kind(exports: &[Export], name: *const c_char) -> c_int {
    match find(exports, name) {
        Some(_) => KIND_HOST_BYTES,
        None => KIND_UNKNOWN,
    }
}

/// Copy `bytes` into a buffer only [`release`] frees.
unsafe fn give(bytes: &[u8], out: *mut *mut u8, len: *mut usize) -> bool {
    let buffer = malloc(bytes.len().max(1)).cast::<u8>();
    if buffer.is_null() {
        return false;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    *out = buffer;
    *len = bytes.len();
    true
}

/// # Safety
/// `ptr` is null or a buffer this image gave out and nobody has released.
pub unsafe fn release(ptr: *mut u8) {
    free(ptr.cast());
}

/// # Safety
/// The arguments are those of one `erlkonig_faculty_call_host`.
pub unsafe fn call_host(
    exports: &[Export],
    name: *const c_char,
    op: Option<HostOpCb>,
    host_free: Option<HostFreeCb>,
    ctx: *mut c_void,
    out: *mut *mut u8,
    len: *mut usize,
) -> c_int {
    if name.is_null() || out.is_null() || len.is_null() {
        return BAD_CALL;
    }
    *out = std::ptr::null_mut();
    *len = 0;
    let (Some(op), Some(host_free)) = (op, host_free) else {
        return BAD_CALL;
    };
    let Some((_, body)) = find(exports, name) else {
        return UNKNOWN_EXPORT;
    };
    let host = Host::new(op, host_free, ctx);
    match host.run(body) {
        Outcome::Text(text) if give(text.as_bytes(), out, len) => OK,
        Outcome::Text(_) => NO_MEMORY,
        Outcome::Error(error) => {
            give(error.as_bytes(), out, len);
            GUEST_ERROR
        }
        Outcome::Panic => GUEST_PANIC,
    }
}

/// A call to an export kind this guest does not have.
///
/// # Safety
/// `out` and `len` are null or writable.
pub unsafe fn no_such_export(out: *mut *mut u8, len: *mut usize) -> c_int {
    if out.is_null() || len.is_null() {
        return BAD_CALL;
    }
    *out = std::ptr::null_mut();
    *len = 0;
    UNKNOWN_EXPORT
}

/// Export tools as an Erlkonig native faculty image.
#[macro_export]
macro_rules! export_faculty {
    ($($symbol:literal => $body:path),+ $(,)?) => {
        const EXPORTS: &[$crate::abi::Export] = &[$(($symbol, $body)),+];

        #[no_mangle]
        pub extern "C" fn erlkonig_faculty_abi_version() -> u32 {
            $crate::abi::ABI_VERSION
        }
        #[no_mangle]
        pub unsafe extern "C" fn erlkonig_faculty_export_kind(
            name: *const ::std::ffi::c_char,
        ) -> ::std::ffi::c_int {
            $crate::abi::export_kind(EXPORTS, name)
        }
        #[no_mangle]
        pub extern "C" fn erlkonig_faculty_init(_runtime: ::std::ffi::c_int) -> ::std::ffi::c_int {
            0
        }
        #[no_mangle]
        pub extern "C" fn erlkonig_faculty_thread_init() {}
        #[no_mangle]
        pub extern "C" fn erlkonig_faculty_thread_finalize() {}
        #[no_mangle]
        pub unsafe extern "C" fn erlkonig_faculty_call_utf8(
            _name: *const ::std::ffi::c_char,
            _input: *const u8,
            _input_len: usize,
            out: *mut *mut u8,
            len: *mut usize,
        ) -> ::std::ffi::c_int {
            $crate::abi::no_such_export(out, len)
        }
        #[no_mangle]
        pub unsafe extern "C" fn erlkonig_faculty_call_bytes(
            _name: *const ::std::ffi::c_char,
            _input: *const u8,
            _input_len: usize,
            out: *mut *mut u8,
            len: *mut usize,
        ) -> ::std::ffi::c_int {
            $crate::abi::no_such_export(out, len)
        }
        #[no_mangle]
        pub unsafe extern "C" fn erlkonig_faculty_call_host(
            name: *const ::std::ffi::c_char,
            op: Option<$crate::HostOpCb>,
            host_free: Option<$crate::HostFreeCb>,
            ctx: *mut ::std::ffi::c_void,
            _input: *const u8,
            _input_len: usize,
            out: *mut *mut u8,
            len: *mut usize,
        ) -> ::std::ffi::c_int {
            $crate::abi::call_host(EXPORTS, name, op, host_free, ctx, out, len)
        }
        #[no_mangle]
        pub unsafe extern "C" fn erlkonig_faculty_free(ptr: *mut u8) {
            $crate::abi::release(ptr)
        }
    };
}
