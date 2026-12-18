//! Windows: a display power request, plus the thread execution state.
//!
//! `PowerCreateRequest` with display and system required is the request
//! Windows shows in `powercfg /requests`. It keeps the panel from dimming or
//! turning off and keeps the machine from idle sleep for as long as the
//! handle is open. It is not tied to a thread.
//!
//! `SetThreadExecutionState` with display required also suppresses the
//! screensaver. That state belongs to the calling thread, so it is taken on
//! the wake worker, which stays alive until the player exits, and cleared
//! from that same thread when the guard drops.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, PowerClearRequest, PowerCreateRequest,
    PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest, SetThreadExecutionState,
};
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::core::PWSTR;

/// `POWER_REQUEST_CONTEXT_VERSION` in the Windows headers.
const CONTEXT_VERSION: u32 = 0;
const REASON: &str = "Playing video";

pub(super) struct Guard {
    power: Option<PowerHold>,
    execution: bool,
}

struct PowerHold {
    handle: HANDLE,
    system_set: bool,
    display_set: bool,
}

impl Drop for PowerHold {
    fn drop(&mut self) {
        // SAFETY: the handle came from PowerCreateRequest and has not been closed.
        unsafe {
            if self.display_set {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
            }
            if self.system_set {
                let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.power.take();
        if self.execution {
            set_execution(false);
        }
    }
}

pub(super) fn acquire() -> Result<Guard, String> {
    let power = create_power();
    let execution = set_execution(true);
    match power {
        Ok(hold) => Ok(Guard { power: Some(hold), execution }),
        Err(error) => {
            if execution {
                Ok(Guard { power: None, execution: true })
            } else {
                Err(error)
            }
        }
    }
}

fn create_power() -> Result<PowerHold, String> {
    let mut wide: Vec<u16> = REASON.encode_utf16().chain(std::iter::once(0)).collect();
    let context = REASON_CONTEXT {
        Version: CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(wide.as_mut_ptr()) },
    };
    // SAFETY: `context` and the reason string stay alive for the call, which copies them.
    let handle = unsafe { PowerCreateRequest(&context) }.map_err(|error| format!("PowerCreateRequest: {error}"))?;
    let mut hold = PowerHold { handle, system_set: false, display_set: false };
    // Try both system and display requests: on Modern Standby systems display
    // is what keeps the panel and session active, while S3 desktops also honor
    // system required. Succeed if at least one takes effect.
    // SAFETY: `handle` is the request just created.
    let system_err = match unsafe { PowerSetRequest(hold.handle, PowerRequestSystemRequired) } {
        Ok(()) => {
            hold.system_set = true;
            None
        }
        Err(error) => Some(format!("PowerSetRequest system: {error}")),
    };
    // SAFETY: same handle, still open.
    let display_err = match unsafe { PowerSetRequest(hold.handle, PowerRequestDisplayRequired) } {
        Ok(()) => {
            hold.display_set = true;
            None
        }
        Err(error) => Some(format!("PowerSetRequest display: {error}")),
    };
    if !hold.system_set && !hold.display_set {
        let errs: Vec<String> = [system_err, display_err].into_iter().flatten().collect();
        return Err(errs.join("; "));
    }
    Ok(hold)
}

/// Returns whether the execution state now matches `on`.
fn set_execution(on: bool) -> bool {
    let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: no pointers. The flags are the documented display and system set.
    let previous = unsafe { SetThreadExecutionState(flags) };
    // SetThreadExecutionState returns 0 (NULL) only on failure; otherwise it
    // returns the thread's previous execution state (ES_CONTINUOUS when idle).
    previous.0 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_request_can_be_taken_and_released() {
        // Start from a clean thread execution state.
        assert!(set_execution(false));

        let first = acquire().expect("display power request");
        assert!(first.power.is_some(), "PowerCreateRequest hold should be active");
        assert!(first.execution, "SetThreadExecutionState should be active");
        drop(first);

        // Verify the thread's execution state no longer holds display/system flags.
        let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        assert_ne!(prev.0, 0);
        assert_eq!(prev.0 & ES_DISPLAY_REQUIRED.0, 0, "ES_DISPLAY_REQUIRED must be cleared on drop");
        assert_eq!(prev.0 & ES_SYSTEM_REQUIRED.0, 0, "ES_SYSTEM_REQUIRED must be cleared on drop");

        let second = acquire().expect("display power request again");
        assert!(second.power.is_some());
        assert!(second.execution);
        drop(second);
    }
}
