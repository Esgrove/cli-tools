//! Keeping the computer awake while a program works without any input.
//!
//! [`PowerRequest`] asks Windows not to go to sleep by itself, and does nothing on other platforms.
//! The display may still turn off, and the user can still put the computer to sleep.

use std::io;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, HandleOrInvalid, OwnedHandle};

#[cfg(windows)]
use windows_sys::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
};
#[cfg(windows)]
use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};

#[cfg(windows)]
use crate::utils::null_terminated;

/// A request to the operating system to stay awake, which ends when it is dropped.
#[derive(Debug)]
pub struct PowerRequest {
    /// The request, which Windows forgets when its handle closes.
    #[cfg(windows)]
    handle: OwnedHandle,
    /// Whether the computer is kept awake.
    is_active: bool,
}

impl PowerRequest {
    /// Create a request that is not active yet.
    ///
    /// `reason` tells the user what keeps the computer awake, in the list of `powercfg /requests`.
    ///
    /// # Errors
    /// Returns an error if the operating system refuses the request.
    #[cfg_attr(
        not(windows),
        expect(clippy::unnecessary_wraps, reason = "the request can only be refused on Windows")
    )]
    pub fn new(reason: &str) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let mut reason = null_terminated(reason.encode_utf16());
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: reason.as_mut_ptr(),
                },
            };
            // SAFETY: The context and its null terminated text live through the call, which copies them.
            // The returned handle is not owned by anything else.
            #[expect(unsafe_code, reason = "the standard library has no power requests")]
            let handle = unsafe { HandleOrInvalid::from_raw_handle(PowerCreateRequest(&raw const context)) };
            Ok(Self {
                handle: OwnedHandle::try_from(handle).map_err(|_| io::Error::last_os_error())?,
                is_active: false,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = reason;
            Ok(Self { is_active: false })
        }
    }

    /// Whether the request keeps the computer awake.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.is_active
    }

    /// Keep the computer awake, or let it go to sleep again.
    ///
    /// # Errors
    /// Returns an error if the operating system refuses the change.
    #[cfg_attr(
        not(windows),
        expect(
            clippy::unnecessary_wraps,
            clippy::missing_const_for_fn,
            reason = "the request can only be refused on Windows"
        )
    )]
    pub fn set_active(&mut self, is_active: bool) -> io::Result<()> {
        // Windows counts the calls, so a repeated one would need a second call to take it back.
        if is_active == self.is_active {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let change = if is_active { PowerSetRequest } else { PowerClearRequest };
            // SAFETY: The handle comes from `PowerCreateRequest` and is open as long as this value lives.
            #[expect(unsafe_code, reason = "the standard library has no power requests")]
            let succeeded = unsafe { change(self.handle.as_raw_handle(), PowerRequestSystemRequired) } != 0;
            if !succeeded {
                return Err(io::Error::last_os_error());
            }
        }
        self.is_active = is_active;
        Ok(())
    }
}

#[cfg(test)]
mod test_power_request {
    use super::*;

    #[test]
    fn a_request_is_accepted_and_can_be_repeated() {
        let mut request = PowerRequest::new("Test of cli-tools").unwrap();
        assert!(!request.is_active());
        for is_active in [false, true, true, false, false, true] {
            request.set_active(is_active).unwrap();
            assert_eq!(request.is_active(), is_active);
        }
    }
}
