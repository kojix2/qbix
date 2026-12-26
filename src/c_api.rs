#![allow(non_camel_case_types)]

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;

use crate::api::{IndexedBam, LookupOptions};
use crate::commands;
use crate::index::{
    IndexFormat, DEFAULT_BUCKET_BITS, DEFAULT_INDEX_MEMORY_LIMIT, DEFAULT_SORT_THREADS,
};

const QBIX_OK: c_int = 0;
const QBIX_ERR: c_int = -1;

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new("").expect("empty string is valid C"));
}

#[repr(C)]
pub struct qbix_index_t {
    indexed: IndexedBam,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct qbix_hit_t {
    pub virtual_offset: i64,
}

pub type qbix_check_mode_t = c_int;
pub const QBIX_CHECK_QUICK: qbix_check_mode_t = 0;
pub const QBIX_CHECK_FULL: qbix_check_mode_t = 1;

/// Build a read-name index for a BAM file.
///
/// # Safety
///
/// Each non-null path pointer must point to a readable NUL-terminated string
/// that remains valid and unchanged for the duration of the call.
///
/// ```compile_fail,E0308
/// use std::ffi::{c_char, c_int};
/// let _: extern "C" fn(*const c_char, *const c_char, usize) -> c_int =
///     qbix::c_api::qbix_build_index;
/// ```
#[no_mangle]
pub unsafe extern "C" fn qbix_build_index(
    bam_path: *const c_char,
    index_path: *const c_char,
    threads: usize,
) -> c_int {
    c_status(|| {
        let bam_path = unsafe { cstr_arg(bam_path, "bam_path") }?;
        let index_path = unsafe { optional_cstr_arg(index_path, "index_path") }?;
        validate_threads(threads)?;
        commands::build_index(
            bam_path,
            commands::BuildIndexOptions {
                output_index: index_path,
                verbose: false,
                threads,
                memory_limit: DEFAULT_INDEX_MEMORY_LIMIT,
                bucket_bits: DEFAULT_BUCKET_BITS,
                sort_threads: DEFAULT_SORT_THREADS,
                temp_dir: None,
                index_format: IndexFormat::Qbi2,
                qbi2_radix_bits: None,
            },
        )
    })
}

/// Check a read-name index against its BAM file.
///
/// # Safety
///
/// Each non-null path pointer must point to a readable NUL-terminated string
/// that remains valid and unchanged for the duration of the call.
///
/// ```compile_fail,E0308
/// use std::ffi::{c_char, c_int};
/// let _: extern "C" fn(*const c_char, *const c_char, usize, c_int) -> c_int =
///     qbix::c_api::qbix_check_index;
/// ```
#[no_mangle]
pub unsafe extern "C" fn qbix_check_index(
    bam_path: *const c_char,
    index_path: *const c_char,
    threads: usize,
    mode: qbix_check_mode_t,
) -> c_int {
    c_status(|| {
        let bam_path = unsafe { cstr_arg(bam_path, "bam_path") }?;
        let index_path = unsafe { optional_cstr_arg(index_path, "index_path") }?;
        validate_threads(threads)?;
        let mode = check_mode(mode)?;
        commands::check_index(bam_path, index_path, threads, false, mode)
    })
}

/// Open a BAM and its read-name index, returning a handle or a null pointer.
///
/// # Safety
///
/// Each non-null path pointer must point to a readable NUL-terminated string
/// that remains valid and unchanged for the duration of the call.
///
/// ```compile_fail,E0308
/// use std::ffi::c_char;
/// use qbix::c_api::qbix_index_t;
/// let _: extern "C" fn(*const c_char, *const c_char, usize) -> *mut qbix_index_t =
///     qbix::c_api::qbix_index_open;
/// ```
#[no_mangle]
pub unsafe extern "C" fn qbix_index_open(
    bam_path: *const c_char,
    index_path: *const c_char,
    threads: usize,
) -> *mut qbix_index_t {
    c_boxed_ptr(|| {
        let bam_path = unsafe { cstr_arg(bam_path, "bam_path") }?;
        let index_path = unsafe { optional_cstr_arg(index_path, "index_path") }?;
        validate_threads(threads)?;
        let indexed = IndexedBam::open(
            bam_path,
            LookupOptions {
                index_path: index_path.map(PathBuf::from),
                threads,
            },
        )
        .map_err(|err| err.to_string())?;
        Ok(qbix_index_t { indexed })
    })
}

#[no_mangle]
/// # Safety
///
/// `index` must be a valid handle returned by `qbix_index_open`. `read_name`
/// must point to a valid NUL-terminated UTF-8 string. `hits_out` and
/// `hit_count_out` must be valid writable pointers. They are initialized to
/// null and zero before lookup, including when lookup later fails. On success,
/// a non-null `*hits_out` must be released with `qbix_hits_free` and the
/// returned count.
pub unsafe extern "C" fn qbix_index_lookup(
    index: *mut qbix_index_t,
    read_name: *const c_char,
    hits_out: *mut *mut qbix_hit_t,
    hit_count_out: *mut usize,
) -> c_int {
    c_status(|| {
        if hits_out.is_null() {
            return Err("[qbix] hits_out is null".to_string());
        }
        if hit_count_out.is_null() {
            return Err("[qbix] hit_count_out is null".to_string());
        }
        *hits_out = ptr::null_mut();
        *hit_count_out = 0;
        if index.is_null() {
            return Err("[qbix] index handle is null".to_string());
        }
        let read_name = unsafe { cstr_arg(read_name, "read_name") }?;
        let index = &mut *index;
        let hits = index
            .indexed
            .lookup_offsets(read_name)
            .map_err(|err| err.to_string())?;
        let hits = hits
            .into_iter()
            .map(|offset| qbix_hit_t {
                virtual_offset: offset.as_i64(),
            })
            .collect::<Vec<_>>();

        let hit_count = hits.len();
        if hit_count == 0 {
            return Ok(());
        }

        let boxed = hits.into_boxed_slice();
        *hits_out = Box::into_raw(boxed) as *mut qbix_hit_t;
        *hit_count_out = hit_count;
        Ok(())
    })
}

#[no_mangle]
/// # Safety
///
/// `hits` must be either null or a pointer returned by `qbix_index_lookup` with
/// the same `hit_count`. Each non-null allocation must be freed at most once.
pub unsafe extern "C" fn qbix_hits_free(hits: *mut qbix_hit_t, hit_count: usize) {
    c_void(|| {
        if hits.is_null() {
            return;
        }
        let slice = ptr::slice_from_raw_parts_mut(hits, hit_count);
        drop(Box::from_raw(slice));
    });
}

#[no_mangle]
/// # Safety
///
/// `index` must be either null or a handle returned by `qbix_index_open`. Each
/// non-null handle must be closed at most once.
pub unsafe extern "C" fn qbix_index_close(index: *mut qbix_index_t) {
    c_void(|| {
        if !index.is_null() {
            drop(Box::from_raw(index));
        }
    });
}

#[no_mangle]
pub extern "C" fn qbix_last_error() -> *const c_char {
    LAST_ERROR.with(|last_error| last_error.borrow().as_ptr())
}

#[no_mangle]
pub extern "C" fn qbix_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

fn c_status<F>(f: F) -> c_int
where
    F: FnOnce() -> Result<(), String>,
{
    match c_result(f) {
        Ok(()) => {
            clear_last_error();
            QBIX_OK
        }
        Err(err) => {
            set_last_error(err);
            QBIX_ERR
        }
    }
}

fn c_boxed_ptr<F, T>(f: F) -> *mut T
where
    F: FnOnce() -> Result<T, String>,
{
    match c_result(f) {
        Ok(value) => {
            clear_last_error();
            Box::into_raw(Box::new(value))
        }
        Err(err) => {
            set_last_error(err);
            ptr::null_mut()
        }
    }
}

fn c_void<F>(f: F)
where
    F: FnOnce(),
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(()) => clear_last_error(),
        Err(payload) => set_last_error(panic_message(payload)),
    }
}

fn c_result<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => Err(panic_message(payload)),
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("[qbix] panic across C API boundary: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("[qbix] panic across C API boundary: {message}")
    } else {
        "[qbix] panic across C API boundary".to_string()
    }
}

// A non-null pointer must satisfy CStr::from_ptr's requirements for 'a.
unsafe fn cstr_arg<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("[qbix] {name} is null"));
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| format!("[qbix] {name} is not valid UTF-8"))
}

// A non-null pointer has the same requirements as for cstr_arg.
unsafe fn optional_cstr_arg<'a>(ptr: *const c_char, name: &str) -> Result<Option<&'a str>, String> {
    if ptr.is_null() {
        Ok(None)
    } else {
        unsafe { cstr_arg(ptr, name) }.map(Some)
    }
}

fn validate_threads(threads: usize) -> Result<(), String> {
    if threads == 0 {
        return Err("[qbix] threads must be a positive integer".to_string());
    }
    Ok(())
}

fn check_mode(mode: qbix_check_mode_t) -> Result<commands::CheckMode, String> {
    match mode {
        QBIX_CHECK_QUICK => Ok(commands::CheckMode::Quick),
        QBIX_CHECK_FULL => Ok(commands::CheckMode::Full),
        _ => Err(format!("[qbix] unsupported check mode: {mode}")),
    }
}

fn clear_last_error() {
    set_last_error(String::new());
}

fn set_last_error(err: String) {
    let err = err.replace('\0', " ");
    LAST_ERROR.with(|last_error| {
        *last_error.borrow_mut() = CString::new(err).expect("interior NULs were replaced");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_status_converts_panic_to_error() {
        let status = c_status(|| panic!("boom"));

        assert_eq!(status, QBIX_ERR);
        let error = unsafe { CStr::from_ptr(qbix_last_error()) }
            .to_string_lossy()
            .into_owned();
        assert!(error.contains("panic across C API boundary: boom"));
    }
}
