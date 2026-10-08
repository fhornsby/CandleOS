//! Password check through PAM, for the lock screen.
//!
//! A minimal binding: start a transaction for the current user, answer the
//! password prompts with the typed password, authenticate, end. The PAM
//! service is `lindos-lock` (`resources/pam.d/lindos-lock`), falling back to
//! `login` when it is not installed.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::Path,
    ptr,
};

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type ConvFn =
    unsafe extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

#[repr(C)]
struct PamConv {
    conv: ConvFn,
    appdata_ptr: *mut c_void,
}

#[repr(C)]
struct PamHandle {
    _private: [u8; 0],
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conv: *const PamConv,
        handle: *mut *mut PamHandle,
    ) -> c_int;
    fn pam_authenticate(handle: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_setcred(handle: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_end(handle: *mut PamHandle, status: c_int) -> c_int;
    fn pam_strerror(handle: *mut PamHandle, errnum: c_int) -> *const c_char;
}

const PAM_REFRESH_CRED: c_int = 0x0010;

/// Answers every hidden or visible prompt with the password.
unsafe extern "C" fn converse(
    count: c_int,
    messages: *mut *const PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    if count <= 0 || messages.is_null() || responses.is_null() {
        return PAM_CONV_ERR;
    }
    // SAFETY: PAM passes `count` messages and frees the responses with
    // free(); everything we hand over comes from calloc/strdup.
    unsafe {
        let password = data as *const c_char;
        let replies = libc::calloc(count as usize, size_of::<PamResponse>()) as *mut PamResponse;
        if replies.is_null() {
            return PAM_BUF_ERR;
        }
        for i in 0..count as usize {
            let message = *messages.add(i);
            if message.is_null() {
                continue;
            }
            match (*message).msg_style {
                PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                    let copy = libc::strdup(password);
                    if copy.is_null() {
                        for j in 0..i {
                            free_secret((*replies.add(j)).resp);
                        }
                        libc::free(replies.cast());
                        return PAM_BUF_ERR;
                    }
                    (*replies.add(i)).resp = copy;
                }
                // Info and error texts: nothing to answer.
                _ => {}
            }
        }
        *responses = replies;
    }
    PAM_SUCCESS
}

/// Zero then free a C string we allocated.
unsafe fn free_secret(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: `s` is a NUL-terminated string from strdup.
        unsafe {
            let len = libc::strlen(s);
            ptr::write_bytes(s, 0, len);
            libc::free(s.cast());
        }
    }
}

fn service() -> &'static CStr {
    let installed =
        ["/etc/pam.d/lindos-lock", "/usr/lib/pam.d/lindos-lock", "/usr/local/etc/pam.d/lindos-lock"]
            .iter()
            .any(|p| Path::new(p).exists());
    if installed { c"lindos-lock" } else { c"login" }
}

/// The login name of the current user.
pub fn login_name() -> Option<String> {
    // SAFETY: getpwuid returns static storage or null; copied out at once.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_name.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned())
    }
}

/// Check `password` for the current user. Blocks (PAM may sleep after a
/// failure); run it off the UI thread.
pub fn authenticate(password: String) -> Result<(), String> {
    let user = login_name().ok_or("Unknown user")?;
    let user = CString::new(user).map_err(|_| "Invalid user name")?;
    let mut password = password.into_bytes();
    let secret = CString::new(std::mem::take(&mut password)).map_err(|_| "Invalid password")?;
    let conv = PamConv { conv: converse, appdata_ptr: secret.as_ptr() as *mut c_void };
    let mut handle: *mut PamHandle = ptr::null_mut();
    // SAFETY: all pointers outlive the transaction, which ends below.
    let result = unsafe {
        let status = pam_start(service().as_ptr(), user.as_ptr(), &conv, &mut handle);
        if status != PAM_SUCCESS {
            return Err(format!("PAM unavailable ({status})"));
        }
        let status = pam_authenticate(handle, 0);
        let result = if status == PAM_SUCCESS {
            // Renew Kerberos tickets and the like; failure is not fatal.
            pam_setcred(handle, PAM_REFRESH_CRED);
            Ok(())
        } else {
            let text = pam_strerror(handle, status);
            Err(if text.is_null() {
                format!("PAM error {status}")
            } else {
                CStr::from_ptr(text).to_string_lossy().into_owned()
            })
        };
        pam_end(handle, status);
        result
    };
    // Wipe our copy of the password.
    let mut bytes = secret.into_bytes_with_nul();
    bytes.iter_mut().for_each(|b| *b = 0);
    std::hint::black_box(&bytes);
    result
}
