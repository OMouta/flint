//! Handing foreground rights to the UI process.
//!
//! Windows refuses `SetForegroundWindow` from a process that did not receive the most recent
//! input, which is exactly the palette's situation: the core receives the hotkey, but the UI
//! owns the window. `AllowSetForegroundWindow` is the supported way to pass that right across,
//! and it is why the palette can appear over a full-screen game rather than behind it
//! (spec §20).

use tracing::debug;
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// Grants `process_id` the right to bring one of its windows to the foreground.
///
/// The grant is consumed by the next foreground change, so it is renewed on every activation
/// rather than set once.
pub fn grant_to(process_id: u32) {
    // Safety: takes a process id by value and has no pointer arguments. Failure is reported
    // through the return value, not through unsound behaviour.
    if let Err(error) = unsafe { AllowSetForegroundWindow(process_id) } {
        // Not worth surfacing: the palette will still show, it may just not take focus. Worth
        // logging, because "the palette appears but does not accept typing" is otherwise a
        // baffling report to receive (spec §23).
        debug!(process_id, %error, "could not grant foreground rights to the ui");
    }
}
