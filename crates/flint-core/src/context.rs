//! Shared state that IPC methods operate on.
//!
//! Method handlers get this instead of reaching for globals, so what a method can touch is
//! visible in its signature. Subsystems are added here as they land.

use flint_proto::hotkey::Hotkey;
use tokio::sync::broadcast;

use crate::hotkey::{Activation, HotkeyRegistration};
use crate::search::SharedIndex;

/// Everything the core exposes to its clients.
#[derive(Debug, Default)]
pub struct CoreContext {
    /// `None` when registration failed. The palette then has no global shortcut, but every
    /// other feature still works.
    hotkey: Option<HotkeyRegistration>,

    /// Built at startup and updated in place from there. Empty only in tests and before the
    /// first build.
    index: SharedIndex,
}

impl CoreContext {
    #[must_use]
    pub fn new(hotkey: Option<HotkeyRegistration>) -> Self {
        Self {
            hotkey,
            index: SharedIndex::default(),
        }
    }

    /// Attaches the search index. Separate from [`CoreContext::new`] because the index is built
    /// from the database, which the hotkey knows nothing about.
    #[must_use]
    pub fn with_index(mut self, index: SharedIndex) -> Self {
        self.index = index;
        self
    }

    /// The live search index.
    #[must_use]
    pub fn index(&self) -> &SharedIndex {
        &self.index
    }

    /// The registered shortcut, or `None` if there is not one.
    #[must_use]
    pub fn hotkey(&self) -> Option<Hotkey> {
        self.hotkey.as_ref().map(HotkeyRegistration::hotkey)
    }

    /// Subscribes to hotkey presses, or `None` if no hotkey is registered.
    #[must_use]
    pub fn subscribe_activations(&self) -> Option<broadcast::Receiver<Activation>> {
        self.hotkey.as_ref().map(HotkeyRegistration::subscribe)
    }

    /// The publishing side, so an activation can be raised without a key press.
    pub(crate) fn activations_sender(&self) -> Option<&broadcast::Sender<Activation>> {
        self.hotkey.as_ref().map(HotkeyRegistration::sender)
    }

    /// Raises the palette as though the hotkey had been pressed.
    ///
    /// Presenting the palette is a core responsibility, and it is not always a key press that
    /// asks for it. Returns false when there is nothing listening.
    pub fn activate(&self) -> bool {
        let Some(sender) = self.activations_sender() else {
            return false;
        };

        sender
            .send(Activation {
                qpc: crate::hotkey::now_qpc(),
            })
            .is_ok()
    }
}
