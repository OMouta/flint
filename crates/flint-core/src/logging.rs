//! Process-wide logging.
//!
//! Logs are the primary diagnostic surface for a background process the user never sees
//! (spec §23). Two rules matter:
//!
//! - **Never log secrets.** Tokens, API keys, and credential contents must not reach a log line,
//!   because diagnostic bundles get attached to public bug reports.
//! - **Never grow without bound.** Flint runs all day, every day; old logs are pruned rather
//!   than accumulated.

use std::io;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

use crate::paths::AppPaths;

/// Overrides the log filter, using the standard `tracing` filter syntax
/// (for example `FLINT_LOG=debug` or `FLINT_LOG=flint_core::ipc=trace`).
pub const LOG_ENV: &str = "FLINT_LOG";

const DEFAULT_FILTER: &str = "info";

/// How many daily log files to keep. A week is enough to investigate a report that arrives a
/// few days late without letting the directory grow forever.
const MAX_LOG_FILES: usize = 7;

#[derive(Debug, thiserror::Error)]
pub enum LoggingError {
    #[error("failed to open the log file in {dir}")]
    OpenLogFile {
        dir: String,
        #[source]
        source: io::Error,
    },

    #[error("a global logger is already installed")]
    AlreadyInitialized,
}

/// Flushes buffered log lines when dropped.
///
/// Logging is non-blocking so a slow disk cannot stall the palette hot path, which means the
/// writer thread needs an explicit flush on shutdown. Hold this for the life of the process.
#[derive(Debug)]
pub struct LogGuard(#[allow(dead_code, reason = "held for its Drop impl")] WorkerGuard);

/// Installs the global subscriber, writing to a daily-rotated file and to stdout.
///
/// Returns an error if called twice — the caller decides whether that is fatal.
pub fn init(paths: &AppPaths) -> Result<LogGuard, LoggingError> {
    let logs_dir = paths.logs_dir();

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("flint-core")
        .filename_suffix("log")
        .max_log_files(MAX_LOG_FILES)
        .build(&logs_dir)
        .map_err(|source| LoggingError::OpenLogFile {
            dir: logs_dir.display().to_string(),
            source: io::Error::other(source),
        })?;

    let (file_writer, guard) = tracing_appender::non_blocking(appender);

    let filter =
        EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));

    tracing_subscriber::registry()
        .with(filter)
        // No ANSI in the file: it is read as plain text in diagnostic bundles.
        .with(fmt::layer().with_writer(file_writer).with_ansi(false))
        .with(fmt::layer().with_writer(io::stdout))
        .try_init()
        .map_err(|_| LoggingError::AlreadyInitialized)?;

    Ok(LogGuard(guard))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn init_writes_a_rotating_log_file() {
        let root = std::env::temp_dir().join(format!("flint-logging-{}", std::process::id()));
        let paths = AppPaths::with_root(root.clone());
        paths.ensure_dirs().expect("dirs should be creatable");

        let guard = init(&paths).expect("logging should initialize");
        tracing::info!("smoke test line");
        // Dropping the guard flushes the writer thread, so the file is complete afterwards.
        drop(guard);

        let logs: Vec<PathBuf> = std::fs::read_dir(paths.logs_dir())
            .expect("logs dir should exist")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();

        assert!(!logs.is_empty(), "expected a log file in {:?}", logs);

        let contents = std::fs::read_to_string(&logs[0]).expect("log should be readable");
        assert!(
            contents.contains("smoke test line"),
            "log did not contain the test line: {contents}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
