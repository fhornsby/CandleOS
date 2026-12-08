// Copyright The pipewire-rs Contributors.
// SPDX-License-Identifier: MIT

#[allow(non_upper_case_globals)]
#[allow(non_camel_case_types)]
#[allow(non_snake_case)]
#[allow(unpredictable_function_pointer_comparisons)]
#[allow(unnecessary_transmutes)]
#[allow(clippy::all)]
mod bindings {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
pub use bindings::*;

// Candle: FreeBSD's libutil has pw_init of its own (the password database),
// so FreeBSD's PipeWire package renames these two in pipewire.h
// (`#define pw_init pipewire_init`), which bindgen does not turn into
// functions. Declare them under the names the library exports; build.rs
// sets the cfg when the header renames them.
#[cfg(pw_init_renamed)]
unsafe extern "C" {
    #[link_name = "pipewire_init"]
    pub fn pw_init(argc: *mut ::std::os::raw::c_int, argv: *mut *mut *mut ::std::os::raw::c_char);
    #[link_name = "pipewire_deinit"]
    pub fn pw_deinit();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init() {
        unsafe {
            pw_init(std::ptr::null_mut(), std::ptr::null_mut());
            pw_deinit();
        }
    }
}
