//! Graceful shutdown signalling.

use std::fmt;

use tracing::warn;

/// Why the process is stopping. Recorded in the log so an unexpected exit is explainable
/// after the fact (spec §23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    /// Ctrl+C, or the console window closing.
    Interrupt,
    /// The OS asked the process to stop.
    SystemSignal,
}

impl fmt::Display for ShutdownReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Interrupt => "interrupt",
            Self::SystemSignal => "system signal",
        };
        f.write_str(text)
    }
}

/// Waits until the process is asked to stop.
///
/// This parks on an OS signal rather than polling, which is what keeps idle CPU at zero
/// (spec §15.3).
pub async fn wait_for_signal() -> ShutdownReason {
    #[cfg(windows)]
    {
        let mut close = match tokio::signal::windows::ctrl_close() {
            Ok(signal) => signal,
            Err(error) => {
                // Losing one shutdown source is not fatal; Ctrl+C still works.
                warn!(%error, "could not listen for the console close signal");
                return wait_for_ctrl_c().await;
            }
        };

        tokio::select! {
            reason = wait_for_ctrl_c() => reason,
            _ = close.recv() => ShutdownReason::SystemSignal,
        }
    }

    #[cfg(not(windows))]
    {
        wait_for_ctrl_c().await
    }
}

async fn wait_for_ctrl_c() -> ShutdownReason {
    if let Err(error) = tokio::signal::ctrl_c().await {
        // If the handler cannot be installed there is no way to observe shutdown, so parking
        // forever is wrong — report it and let the caller stop.
        warn!(%error, "could not listen for Ctrl+C");
    }

    ShutdownReason::Interrupt
}
