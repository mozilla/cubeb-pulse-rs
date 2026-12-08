// Copyright © 2017-2018 Mozilla Foundation
//
// This program is made available under an ISC-style license.  See the
// accompanying file LICENSE for details.

mod context;
mod cork_state;
mod intern;
mod stream;

pub use self::context::PulseContext;
use self::intern::Intern;
pub use self::stream::PulseStream;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr;

/// A pointer that cubeb's C API gave us, or that we hand back to it. Rust
/// never dereferences it, so sharing it with the PulseAudio mainloop thread
/// is sound.
#[repr(transparent)]
struct OpaquePtr<T>(*mut T);

unsafe impl<T> Send for OpaquePtr<T> {}
unsafe impl<T> Sync for OpaquePtr<T> {}

// Manual impls: derives would require `T` itself to implement the traits.
impl<T> Clone for OpaquePtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for OpaquePtr<T> {}

impl<T> std::fmt::Debug for OpaquePtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T> Default for OpaquePtr<T> {
    fn default() -> Self {
        OpaquePtr(ptr::null_mut())
    }
}

// helper to convert *const c_char to Option<CStr>
fn try_cstr_from<'str>(s: *const c_char) -> Option<&'str CStr> {
    if s.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(s) })
    }
}
