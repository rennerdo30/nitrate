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
}

impl Drop for PowerHold {
    fn drop(&mut self) {
        // SAFETY: the handle came from PowerCreateRequest and has not been closed.
        unsafe {
            let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
            let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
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
    let hold = PowerHold { handle };
    // System required first: a display request is only honored together with it.
    // SAFETY: `handle` is the request just created.
    unsafe { PowerSetRequest(hold.handle, PowerRequestSystemRequired) }
        .map_err(|error| format!("PowerSetRequest system: {error}"))?;
    // SAFETY: same handle, still open.
    unsafe { PowerSetRequest(hold.handle, PowerRequestDisplayRequired) }
        .map_err(|error| format!("PowerSetRequest display: {error}"))?;
    Ok(hold)
}

/// Returns whether the execution state now matches `on`.
fn set_execution(on: bool) -> bool {
    let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: no pointers. The flags are the documented display and system set.
    let previous = unsafe { SetThreadExecutionState(flags) };
    // A zero return means the call was ignored. Clearing reports the previous
    // state, which is zero only when nothing was held.
    !on || previous.0 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_request_can_be_taken_and_released() {
        let first = acquire().expect("display power request");
        drop(first);
        let second = acquire().expect("display power request again");
        drop(second);
    }
}
