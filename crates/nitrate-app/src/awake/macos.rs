//! macOS: display and system idle assertions.
//!
//! `PreventUserIdleDisplaySleep` keeps the panel from dimming, blocks display
//! sleep, and stops the screensaver while a video is playing.
//! `PreventUserIdleSystemSleep` keeps the machine from idle sleep so playback
//! is not suspended out from under the display assertion. Both are released
//! with `IOPMAssertionRelease` when the guard drops. Closing the process
//! releases any assertion this process still holds.

use std::ffi::{CString, c_char, c_void};

type CfStringRef = *const c_void;

const LEVEL_ON: u32 = 255;
const SUCCESS: i32 = 0;
const UTF8: u32 = 0x0800_0100;
const REASON: &str = "Playing video";

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(allocator: *const c_void, cstr: *const c_char, encoding: u32) -> CfStringRef;
    fn CFRelease(value: CfStringRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CfStringRef,
        assertion_level: u32,
        reason: CfStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

// Held only to be dropped: that releases the assertions.
#[allow(dead_code)]
pub(super) struct Guard {
    display: Option<Assertion>,
    system: Option<Assertion>,
}

struct Assertion(u32);

impl Drop for Assertion {
    fn drop(&mut self) {
        // SAFETY: the id came from a successful IOPMAssertionCreateWithName.
        unsafe {
            IOPMAssertionRelease(self.0);
        }
    }
}

struct CfString(CfStringRef);

impl Drop for CfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from CFStringCreateWithCString.
            unsafe { CFRelease(self.0) }
        }
    }
}

impl CfString {
    fn new(text: &str) -> Result<Self, String> {
        let c = CString::new(text).map_err(|_| format!("assertion text contains a NUL: {text}"))?;
        // SAFETY: `c` is a NUL-terminated UTF-8 string and outlives the call.
        let ptr = unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) };
        if ptr.is_null() { Err(format!("could not build an assertion string for {text}")) } else { Ok(Self(ptr)) }
    }
}

pub(super) fn acquire() -> Result<Guard, String> {
    let reason = CfString::new(REASON)?;
    let display = create_assertion("PreventUserIdleDisplaySleep", reason.0);
    let system = create_assertion("PreventUserIdleSystemSleep", reason.0);
    match (display, system) {
        (Ok(display), Ok(system)) => Ok(Guard { display: Some(display), system: Some(system) }),
        (Ok(display), Err(_)) => Ok(Guard { display: Some(display), system: None }),
        (Err(_), Ok(system)) => Ok(Guard { display: None, system: Some(system) }),
        (Err(display), Err(system)) => Err(format!("{display}; {system}")),
    }
}

fn create_assertion(kind: &str, reason: CfStringRef) -> Result<Assertion, String> {
    let name = CfString::new(kind)?;
    let mut id = 0u32;
    // SAFETY: both strings are live CFStringRefs. `id` is a local out-parameter.
    let rc = unsafe { IOPMAssertionCreateWithName(name.0, LEVEL_ON, reason, &mut id) };
    if rc != SUCCESS || id == 0 { Err(format!("{kind} failed ({rc})")) } else { Ok(Assertion(id)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assertions_can_be_taken_and_released() {
        let first = acquire().expect("display assertion");
        assert!(first.display.is_some(), "PreventUserIdleDisplaySleep should be active");
        drop(first);
        let second = acquire().expect("display assertion again");
        assert!(second.display.is_some());
        drop(second);
    }
}
