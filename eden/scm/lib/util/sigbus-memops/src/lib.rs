/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::c_int;
use std::ffi::c_uint;
use std::ffi::c_void;

unsafe extern "C" {
    #[link_name = "sigbus_is_protected"]
    fn ffi_is_protected() -> bool;

    #[link_name = "sigbus_install_handler"]
    fn ffi_install_handler() -> c_int;

    #[link_name = "sigbus_set_retry_budget"]
    fn ffi_set_retry_budget(retry_budget: c_uint);

    #[link_name = "sigbus_try_memcpy"]
    fn ffi_try_memcpy(dst: *mut c_void, src: *const c_void, len: usize) -> bool;

    #[link_name = "sigbus_try_memcmp"]
    fn ffi_try_memcmp(
        lhs: *const c_void,
        rhs: *const c_void,
        len: usize,
        result: *mut c_int,
    ) -> bool;

    #[link_name = "sigbus_try_strcmp"]
    fn ffi_try_strcmp(lhs: *const c_void, rhs: *const c_void, result: *mut c_int) -> bool;

    #[link_name = "sigbus_try_read"]
    fn ffi_try_read(src: *const c_void, len: usize) -> bool;

    #[link_name = "sigbus_try_store_u64"]
    fn ffi_try_store_u64(dst: *mut c_void, value: u64) -> bool;

    #[cfg(not(windows))]
    #[link_name = "sigbus_try_handle"]
    fn ffi_try_handle(signo: c_int, info: *mut c_void, ucontext: *mut c_void) -> bool;
}

/// Returns whether SIGBUS protection is available on this target.
pub fn is_protected() -> bool {
    // SAFETY: This FFI function has no arguments or safety preconditions.
    unsafe { ffi_is_protected() }
}

/// Installs the process-wide handler needed by the protected operations.
///
/// Unrecognized signals are delegated to the handler that was installed
/// previously. Calling this function more than once has no effect.
pub fn install_handler() -> std::io::Result<()> {
    // SAFETY: This FFI function has no arguments or safety preconditions.
    let error = unsafe { ffi_install_handler() };
    if error == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(error))
    }
}

/// Sets the process-wide budget for retrying unhandled synchronous BUS_ADRERR
/// faults. The default budget is zero.
pub fn set_retry_budget(retry_budget: u32) {
    // SAFETY: This FFI function accepts any unsigned retry count.
    unsafe { ffi_set_retry_budget(retry_budget) }
}

/// Tries to copy `len` bytes from `src` to `dst`.
///
/// Returns `false` if a recognized synchronous SIGBUS interrupts the copy.
/// The destination may have been partially modified in that case.
///
/// # Safety
///
/// `src` and `dst` must each identify a mapped range of at least `len` bytes
/// and must not overlap. On protected platforms, [`install_handler`] must have
/// been called or the process SIGBUS handler must call [`try_handle`] before
/// delegating to its fallback handler.
pub unsafe fn try_memcpy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // SAFETY: By this function's contract, `dst` and `src` identify valid,
    // non-overlapping ranges of `len` bytes. Casting to `c_void` preserves
    // their addresses and provenance.
    unsafe { ffi_try_memcpy(dst.cast(), src.cast(), len) }
}

/// Tries to compare `len` bytes at `lhs` and `rhs`.
///
/// Returns the ordering of the first differing bytes, or `None` if a
/// recognized synchronous SIGBUS interrupts the comparison.
///
/// # Safety
///
/// `lhs` and `rhs` must each identify a mapped range of at least `len` bytes.
/// On protected platforms, [`install_handler`] must have been called or the
/// process SIGBUS handler must call [`try_handle`] before delegating to its
/// fallback handler.
pub unsafe fn try_memcmp(lhs: *const u8, rhs: *const u8, len: usize) -> Option<std::cmp::Ordering> {
    let mut result = 0;
    // SAFETY: By this function's contract, `lhs` and `rhs` identify mapped
    // ranges of `len` bytes. `result` is valid for the duration of the call.
    if unsafe { ffi_try_memcmp(lhs.cast(), rhs.cast(), len, &mut result) } {
        Some(result.cmp(&0))
    } else {
        None
    }
}

/// Tries to compare the null-terminated strings at `lhs` and `rhs`.
///
/// Returns the ordering of the first differing bytes, or `None` if a
/// recognized synchronous SIGBUS interrupts the comparison.
///
/// # Safety
///
/// Each input must be null-terminated within readable mapped memory unless the
/// comparison encounters a differing byte first. On protected platforms,
/// [`install_handler`] must have been called or the process SIGBUS handler must
/// call [`try_handle`] before delegating to its fallback handler.
pub unsafe fn try_strcmp(
    lhs: *const std::ffi::c_char,
    rhs: *const std::ffi::c_char,
) -> Option<std::cmp::Ordering> {
    let mut result = 0;
    // SAFETY: By this function's contract, both inputs are readable through
    // the first differing byte or their null terminators. `result` is valid
    // for the duration of the call.
    if unsafe { ffi_try_strcmp(lhs.cast(), rhs.cast(), &mut result) } {
        Some(result.cmp(&0))
    } else {
        None
    }
}

/// Tries to read `len` bytes starting at `src`.
///
/// Returns `false` if a recognized synchronous SIGBUS interrupts the read.
///
/// # Safety
///
/// `src` must identify a mapped range of at least `len` bytes. On protected
/// platforms, [`install_handler`] must have been called or the process SIGBUS
/// handler must call [`try_handle`] before delegating to its fallback handler.
pub unsafe fn try_read(src: *const u8, len: usize) -> bool {
    // SAFETY: By this function's contract, `src` identifies a mapped range of
    // `len` bytes. Casting to `c_void` preserves its address and provenance.
    unsafe { ffi_try_read(src.cast(), len) }
}

/// Tries to store `value` at `dst` as one aligned 8-byte store, so that `dst`
/// holds either its previous contents or `value` afterwards, never a mix.
///
/// Returns `false` if a recognized synchronous SIGBUS interrupts the store;
/// nothing is written in that case.
///
/// # Safety
///
/// `dst` must be 8-byte aligned and identify a mapped range of 8 bytes. On
/// protected platforms, [`install_handler`] must have been called or the
/// process SIGBUS handler must call [`try_handle`] before delegating to its
/// fallback handler.
pub unsafe fn try_store_u64(dst: *mut u64, value: u64) -> bool {
    // SAFETY: By this function's contract, `dst` is an aligned, mapped
    // 8-byte location. Casting to `c_void` preserves its address and
    // provenance.
    unsafe { ffi_try_store_u64(dst.cast(), value) }
}

/// Tries to handle a synchronous SIGBUS raised by [`try_memcpy`],
/// [`try_memcmp`], [`try_strcmp`], [`try_read`], or [`try_store_u64`], or
/// an unhandled BUS_ADRERR when retry budget remains.
///
/// # Safety
///
/// `info` and `ucontext` must be the pointers supplied to an SA_SIGINFO signal
/// handler for `signo`. When this returns `true`, the handler must return
/// immediately.
#[cfg(not(windows))]
pub unsafe fn try_handle(signo: c_int, info: *mut c_void, ucontext: *mut c_void) -> bool {
    // SAFETY: By this function's contract, `info` and `ucontext` are the exact
    // pointers supplied by the kernel for `signo`, as required by the C API.
    unsafe { ffi_try_handle(signo, info, ucontext) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_and_read_accessible_memory() {
        if !is_protected() {
            return;
        }

        let source = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut destination = [0; 8];

        // SAFETY: Both arrays are valid, equally sized, and non-overlapping.
        assert!(unsafe { try_memcpy(destination.as_mut_ptr(), source.as_ptr(), source.len()) });
        assert_eq!(destination, source);
        assert_eq!(
            unsafe { try_memcmp(source.as_ptr(), destination.as_ptr(), source.len()) },
            Some(std::cmp::Ordering::Equal)
        );
        destination[7] += 1;
        assert_eq!(
            unsafe { try_memcmp(source.as_ptr(), destination.as_ptr(), source.len()) },
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            unsafe { try_memcmp(destination.as_ptr(), source.as_ptr(), source.len()) },
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            unsafe { try_memcmp(std::ptr::null(), std::ptr::null(), 0) },
            Some(std::cmp::Ordering::Equal)
        );
        let apple = b"apple\0";
        let apricot = b"apricot\0";
        assert_eq!(
            unsafe { try_strcmp(apple.as_ptr().cast(), apple.as_ptr().cast()) },
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            unsafe { try_strcmp(apple.as_ptr().cast(), apricot.as_ptr().cast()) },
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            unsafe { try_strcmp(apricot.as_ptr().cast(), apple.as_ptr().cast()) },
            Some(std::cmp::Ordering::Greater)
        );
        let high = [0x80_u8, 0];
        let low = [0x7f_u8, 0];
        assert_eq!(
            unsafe { try_strcmp(high.as_ptr().cast(), low.as_ptr().cast()) },
            Some(std::cmp::Ordering::Greater)
        );
        // SAFETY: `source` is readable for its full length.
        assert!(unsafe { try_read(source.as_ptr(), source.len()) });
        // SAFETY: A zero-length read does not access the pointer.
        assert!(unsafe { try_read(std::ptr::null(), 0) });

        let mut slot: u64 = 0;
        // SAFETY: `slot` is an aligned, writable u64.
        assert!(unsafe { try_store_u64(&mut slot, 0x1122_3344_5566_7788) });
        assert_eq!(slot, 0x1122_3344_5566_7788);
    }

    #[cfg(unix)]
    #[test]
    fn catches_faults_past_end_of_file() {
        use memmap2::MmapOptions;

        if !is_protected() {
            return;
        }

        // SAFETY: `_SC_PAGESIZE` is a valid `sysconf` selector.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(page_size > 0);
        let page_size = page_size as usize;

        let file = tempfile::tempfile().unwrap();
        file.set_len(page_size as u64).unwrap();

        // SAFETY: The file remains open for the mapping lifetime. Mapping past
        // EOF is intentional so accesses to the second page raise SIGBUS.
        let mut mapping = unsafe { MmapOptions::new().len(2 * page_size).map_mut(&file) }.unwrap();

        install_handler().unwrap();

        let source = [0x80; 16];
        // SAFETY: Both pointer ranges are mapped for 16 bytes and do not
        // overlap. Accessing the destination beyond EOF intentionally faults.
        assert!(!unsafe {
            try_memcpy(
                mapping.as_mut_ptr().add(page_size - 8),
                source.as_ptr(),
                source.len(),
            )
        });
        assert_eq!(&mapping[page_size - 8..page_size], &source[..8]);
        // SAFETY: The ranges are mapped, but one comparison operand is beyond
        // EOF and intentionally faults.
        assert_eq!(
            unsafe { try_memcmp(mapping.as_ptr().add(page_size), source.as_ptr(), 1) },
            None
        );
        assert_eq!(
            unsafe { try_memcmp(source.as_ptr(), mapping.as_ptr().add(page_size), 1) },
            None
        );
        assert_eq!(
            unsafe { try_memcmp(mapping.as_ptr().add(page_size - 8), source.as_ptr(), 16) },
            None
        );
        mapping[..page_size].fill(b'a');
        let mut terminated = vec![b'a'; page_size + 1];
        terminated[page_size] = 0;
        // SAFETY: One input is null-terminated. The mapped input intentionally
        // reaches a SIGBUS page before a differing byte or null terminator.
        assert_eq!(
            unsafe { try_strcmp(mapping.as_ptr().cast(), terminated.as_ptr().cast()) },
            None
        );
        assert_eq!(
            unsafe { try_strcmp(terminated.as_ptr().cast(), mapping.as_ptr().cast()) },
            None
        );
        // SAFETY: The ranges are mapped, but accessing bytes beyond EOF
        // intentionally faults.
        assert!(!unsafe { try_read(mapping.as_ptr().add(page_size), 1) });
        assert!(!unsafe { try_read(mapping.as_ptr().add(page_size - 8), 16) });
    }
}
