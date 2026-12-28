mod msg;
use std::ffi::{CStr, c_char, c_int, c_void};

unsafe extern "C" {
    fn malloc(size: usize) -> *mut u8;
    fn free(ptr: *mut u8);
}

#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 { 2 }
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_export_kind(name: *const c_char) -> c_int {
    if name.is_null() { return 0; }
    let s = unsafe { CStr::from_ptr(name) }.to_bytes();
    if s == b"erlkonig_rust_calc" { 3 } else { 0 }
}
#[no_mangle]
pub extern "C" fn erlkonig_faculty_init(_: c_int) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_init() {}
#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_finalize() {}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_free(ptr: *mut u8) {
    if !ptr.is_null() {
        unsafe { free(ptr); }
    }
}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_utf8(
    name: *const c_char, input: *const u8, size: usize, out: *mut *mut u8, len: *mut usize,
) -> c_int {
    unsafe { erlkonig_faculty_call_bytes(name, input, size, out, len) }
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_bytes(
    name: *const c_char, input: *const u8, size: usize, out: *mut *mut u8, len: *mut usize,
) -> c_int {
    if unsafe { CStr::from_ptr(name) }.to_bytes() != b"echo" { return -2; }
    unsafe { copy_result(std::slice::from_raw_parts(input, size), out, len) }
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_host(
    _name: *const c_char,
    _op: *const c_void,
    _host_free: *const c_void,
    _ctx: *mut c_void,
    _in_ptr: *const u8,
    _in_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let bytes = msg::banner().into_bytes();
    unsafe { copy_result(&bytes, out_ptr, out_len) }
}

unsafe fn copy_result(bytes: &[u8], out_ptr: *mut *mut u8, out_len: *mut usize) -> c_int {
    let buf = unsafe { malloc(bytes.len().max(1)) };
    if buf.is_null() { return -3; }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        *out_ptr = buf;
        *out_len = bytes.len();
    }
    0
}
