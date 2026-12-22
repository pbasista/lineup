//! Optional distribution libraries: keep the handle alive until the last call.
use std::ffi::{CStr, c_void};

pub(crate) struct Library(*mut c_void);

impl Library {
    pub(crate) fn open(name: &CStr) -> Option<Self> {
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW) };
        (!handle.is_null()).then(|| Self(handle))
    }

    pub(crate) fn address(&self, name: &CStr) -> *mut c_void {
        unsafe { libc::dlsym(self.0, name.as_ptr()) }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.0) };
    }
}

// Each call site supplies the exact C declaration from the library's headers.
macro_rules! symbol {
    ($lib:expr, $name:literal, $signature:ty) => {{
        let address = $lib.address($name);
        if address.is_null() {
            return None;
        }
        unsafe { std::mem::transmute::<*mut std::ffi::c_void, $signature>(address) }
    }};
}
pub(crate) use symbol;
