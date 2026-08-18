//! Global hotkey registration (spec §9.3).
//!
//! `RegisterHotKey` delivers `WM_HOTKEY` to the message queue of the thread that registered it,
//! so this owns a dedicated thread running a message loop. Passing a null window means no
//! window class or window is needed at all — the thread queue is the delivery mechanism.
//!
//! The thread is not a tokio task: `GetMessageW` blocks, and blocking a runtime worker for the
//! life of the process would starve it.

use std::sync::mpsc as std_mpsc;
use std::thread;

use flint_proto::hotkey::Hotkey;
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, LPARAM, WPARAM};
use windows::Win32::System::Performance::QueryPerformanceCounter;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PostThreadMessageW, WM_APP, WM_HOTKEY,
};

/// Identifies our registration within this thread. Only one hotkey is registered at a time.
const HOTKEY_ID: i32 = 1;

/// Asks the hotkey thread to unregister and exit.
const WM_FLINT_STOP: u32 = WM_APP + 1;

/// How many activations can queue before the oldest is dropped.
///
/// Small on purpose: an activation is only interesting when it is fresh. A subscriber that has
/// fallen behind wants the latest press, not a backlog of stale ones.
const ACTIVATION_BUFFER: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum HotkeyError {
    #[error("{hotkey} is already registered by another application")]
    AlreadyTaken { hotkey: String },

    #[error("Windows refused to register {hotkey} (error {code})")]
    Rejected { hotkey: String, code: u32 },

    #[error("the hotkey thread could not be started")]
    ThreadFailed,
}

/// One press of the global hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activation {
    /// Performance-counter reading taken as early as possible after the press.
    ///
    /// The counter is system-wide, so the UI process can subtract this from its own reading and
    /// get a genuine cross-process latency rather than two unrelated clocks (spec §24).
    pub qpc: i64,
}

/// A live registration. Dropping it unregisters the hotkey and stops the thread.
#[derive(Debug)]
pub struct HotkeyRegistration {
    hotkey: Hotkey,
    thread_id: u32,
    activations: broadcast::Sender<Activation>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HotkeyRegistration {
    /// Registers `hotkey` system-wide.
    ///
    /// Reports [`HotkeyError::AlreadyTaken`] when another application owns the combination,
    /// which is the common case for `Win+`-based shortcuts and needs to reach the user as a
    /// specific message rather than a generic failure (spec §18).
    pub fn register(hotkey: Hotkey) -> Result<Self, HotkeyError> {
        let (ready_tx, ready_rx) = std_mpsc::channel::<Result<u32, HotkeyError>>();
        let (activations, _) = broadcast::channel(ACTIVATION_BUFFER);

        let sender = activations.clone();

        let handle = thread::Builder::new()
            .name("flint-hotkey".to_owned())
            .spawn(move || run(hotkey, &ready_tx, &sender))
            .map_err(|_| HotkeyError::ThreadFailed)?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => {
                info!(%hotkey, "global hotkey registered");
                Ok(Self {
                    hotkey,
                    thread_id,
                    activations,
                    handle: Some(handle),
                })
            }
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            // The thread died before reporting, so there is nothing more specific to say.
            Err(_) => Err(HotkeyError::ThreadFailed),
        }
    }

    /// Subscribes to presses. Each subscriber gets its own queue.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Activation> {
        self.activations.subscribe()
    }

    #[must_use]
    pub fn hotkey(&self) -> Hotkey {
        self.hotkey
    }

    /// The publishing side, used to raise the palette without a key press (spec §9.3).
    pub(crate) fn sender(&self) -> &broadcast::Sender<Activation> {
        &self.activations
    }
}

impl Drop for HotkeyRegistration {
    fn drop(&mut self) {
        // Safety: posting a message to a thread id is sound regardless of whether the thread is
        // still alive; a dead thread simply fails the call.
        let posted = unsafe {
            PostThreadMessageW(
                self.thread_id,
                WM_FLINT_STOP,
                WPARAM::default(),
                LPARAM::default(),
            )
        };

        if posted.is_err() {
            warn!("could not signal the hotkey thread to stop");
            return;
        }

        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            warn!("the hotkey thread panicked");
        }
    }
}

/// Body of the hotkey thread: register, pump messages, unregister.
fn run(
    hotkey: Hotkey,
    ready: &std_mpsc::Sender<Result<u32, HotkeyError>>,
    activations: &broadcast::Sender<Activation>,
) {
    // Safety: reads this thread's own id.
    let thread_id = unsafe { GetCurrentThreadId() };

    // Safety: a null window means WM_HOTKEY goes to this thread's queue, which the loop below
    // reads. The id is unique within the thread.
    let registered =
        unsafe { RegisterHotKey(None, HOTKEY_ID, modifiers_of(hotkey), u32::from(hotkey.key)) };

    if let Err(error) = registered {
        // Safety: reads the calling thread's last error, set by the failed call above.
        let code = unsafe { GetLastError() };
        let failure = if code == ERROR_HOTKEY_ALREADY_REGISTERED {
            HotkeyError::AlreadyTaken {
                hotkey: hotkey.to_string(),
            }
        } else {
            HotkeyError::Rejected {
                hotkey: hotkey.to_string(),
                code: code.0,
            }
        };

        debug!(%error, code = code.0, "RegisterHotKey failed");
        let _ = ready.send(Err(failure));
        return;
    }

    if ready.send(Ok(thread_id)).is_err() {
        // Nobody is waiting, so the registration is already unwanted.
        unregister();
        return;
    }

    pump(activations);
    unregister();
}

/// Blocks on the thread message queue until asked to stop.
fn pump(activations: &broadcast::Sender<Activation>) {
    let mut message = MSG::default();

    loop {
        // Safety: `message` is a valid out-parameter; a null window filters to this thread's
        // queue. Returns 0 on WM_QUIT and -1 on error.
        let result = unsafe { GetMessageW(&raw mut message, None, 0, 0) };

        if result.0 <= 0 {
            if result.0 < 0 {
                error!("the hotkey message loop failed; the global hotkey is now inactive");
            }
            return;
        }

        match message.message {
            WM_HOTKEY => {
                // Timestamped here, before any other work, so the latency measurement covers
                // everything Flint does rather than starting partway through.
                let qpc = now_qpc();

                // An error means nobody is subscribed, which is normal before the UI connects.
                let _ = activations.send(Activation { qpc });
                debug!("global hotkey pressed");
            }
            WM_FLINT_STOP => return,
            _ => {}
        }
    }
}

fn unregister() {
    // Safety: unregisters the id this thread registered. Failing is harmless at shutdown.
    let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
}

fn modifiers_of(hotkey: Hotkey) -> HOT_KEY_MODIFIERS {
    // NOREPEAT stops a held key from firing continuously, which would otherwise queue a burst
    // of activations for a user who simply rested on the shortcut.
    let mut flags = MOD_NOREPEAT;

    if hotkey.modifiers.alt {
        flags |= MOD_ALT;
    }
    if hotkey.modifiers.ctrl {
        flags |= MOD_CONTROL;
    }
    if hotkey.modifiers.shift {
        flags |= MOD_SHIFT;
    }
    if hotkey.modifiers.win {
        flags |= MOD_WIN;
    }

    flags
}

/// Reads the system-wide high-resolution performance counter.
///
/// The counter is shared by every process on the machine, so a reading taken in the core is
/// directly comparable to one taken in the UI. Two independent wall clocks would not be, and
/// that comparability is the whole reason an honest hotkey-to-visible number is possible
/// (spec §24).
#[must_use]
pub fn now_qpc() -> i64 {
    let mut counter = 0i64;

    // Safety: writes through a valid pointer to a local. Cannot fail on any supported Windows
    // version, but a zero reading would silently corrupt a measurement, so it is still checked.
    if unsafe { QueryPerformanceCounter(&raw mut counter) }.is_err() {
        warn!("the performance counter is unavailable; latency will not be measurable");
        return 0;
    }

    counter
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    /// A combination no real application is likely to hold, so the test does not fight the
    /// developer's own shortcuts.
    ///
    /// A hotkey is a machine-wide resource, so each test takes a different key — sharing one
    /// would make the tests conflict with each other rather than with the thing under test.
    fn unlikely_hotkey(key: &str) -> Hotkey {
        format!("Ctrl+Alt+Shift+{key}")
            .parse()
            .expect("should parse")
    }

    #[test]
    fn registers_and_releases_a_hotkey() {
        let hotkey = unlikely_hotkey("F24");

        let registration = HotkeyRegistration::register(hotkey).expect("should register");
        assert_eq!(registration.hotkey(), hotkey);
        drop(registration);

        // Releasing must be complete by the time drop returns, or a restart could not rebind.
        let again = HotkeyRegistration::register(hotkey);
        assert!(again.is_ok(), "the hotkey was not released: {again:?}");
    }

    #[test]
    fn a_taken_hotkey_is_reported_as_such() {
        let hotkey = unlikely_hotkey("F23");
        let held = HotkeyRegistration::register(hotkey).expect("should register");

        let conflict = HotkeyRegistration::register(hotkey);

        assert!(
            matches!(conflict, Err(HotkeyError::AlreadyTaken { .. })),
            "expected a conflict, got {conflict:?}"
        );

        drop(held);
    }

    #[test]
    fn subscribers_receive_activations() {
        let registration =
            HotkeyRegistration::register(unlikely_hotkey("F22")).expect("should register");
        let mut receiver = registration.subscribe();

        // Delivery from a real key press cannot be simulated reliably without touching the
        // desktop, so this covers the fan-out rather than the Windows message itself.
        registration
            .activations
            .send(Activation { qpc: 42 })
            .expect("a subscriber is listening");

        let activation = receiver.try_recv().expect("should have received it");
        assert_eq!(activation.qpc, 42);
    }

    #[test]
    fn modifier_flags_include_norepeat() {
        let flags = modifiers_of("Alt+Space".parse().expect("should parse"));

        assert!(flags & MOD_NOREPEAT != HOT_KEY_MODIFIERS(0));
        assert!(flags & MOD_ALT != HOT_KEY_MODIFIERS(0));
        assert!(flags & MOD_CONTROL == HOT_KEY_MODIFIERS(0));
    }
}
