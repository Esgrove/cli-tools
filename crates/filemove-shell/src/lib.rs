//! Shell extension that hands the pastes and drops of Explorer to filemove.
//!
//! Explorer performs a paste and a left button drop by running the default item of the drop menu.
//! It asks the handlers registered under `DragDropHandlers` for that menu,
//! and [`handler::DropHandler`] puts its own item there and makes it the default.
//! [`decision`] holds the rule about which drops are taken.
//!
//! This code runs inside Explorer, so it does no file work, starts the window program, and returns at once.
//! Every function that Explorer calls catches panics and fails instead, which leaves the drop to Explorer.

#![cfg(windows)]
#![expect(clippy::inline_always, reason = "the COM macro generates such functions")]

mod data_object;
mod decision;
#[expect(
    unsafe_code,
    reason = "the COM macro generates unsafe code outside of the annotated items"
)]
mod handler;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::System::Com::IClassFactory;
use windows_core::{GUID, HRESULT, Interface as _, Result};

use crate::handler::HandlerFactory;

/// Class identifier that `filemove register` writes to the registry.
const HANDLER_CLASS: GUID = GUID::from_u128(0x0324_ebbd_72e7_4735_8c31_0f05_b5ed_527e);

/// Create the factory of the handler, which is how COM opens the library.
///
/// # Safety
/// COM passes valid pointers to the identifiers and to the place for the result.
#[expect(unsafe_code, reason = "COM finds the function by its name and passes raw pointers")]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    interface: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || interface.is_null() || object.is_null() {
        return E_POINTER;
    }
    let result = guard(|| {
        // SAFETY: The pointers are not null, and COM keeps what they point to alive during the call.
        unsafe {
            object.write(std::ptr::null_mut());
            if *class != HANDLER_CLASS {
                return Err(CLASS_E_CLASSNOTAVAILABLE.into());
            }
            IClassFactory::from(HandlerFactory).query(interface, object).ok()
        }
    });
    result.map_or_else(|error| error.code(), |()| S_OK)
}

/// Keep the library loaded, since unloading it could end a thread that still runs in it.
#[expect(unsafe_code, reason = "COM finds the function by its name")]
#[unsafe(no_mangle)]
pub const extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

/// Turn a panic into a failure, since it must not reach Explorer.
fn guard<R>(action: impl FnOnce() -> Result<R>) -> Result<R> {
    catch_unwind(AssertUnwindSafe(action)).unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}
