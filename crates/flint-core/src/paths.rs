//! Filesystem locations Flint owns.
//!
//! Everything lives under a single root so an uninstall has one place to remove and a support
//! request has one place to look (spec §17.2, §23).

use std::env;
use std::io;
use std::path::{Path, PathBuf};

/// Overrides the root directory. Set by tests and by `--data-dir` so a test run or a portable
/// install never touches the real profile.
pub const DATA_DIR_ENV: &str = "FLINT_DATA_DIR";

#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    #[error("LOCALAPPDATA is not set, so the Flint data directory cannot be resolved")]
    MissingLocalAppData,

    #[error("failed to create {path}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Resolved locations for everything Flint persists.
#[derive(Debug, Clone)]
pub struct AppPaths {
    root: PathBuf,
}

impl AppPaths {
    /// Resolves the root from `FLINT_DATA_DIR` if set, otherwise `%LOCALAPPDATA%\Flint`.
    ///
    /// This only computes paths; nothing touches the disk until [`AppPaths::ensure_dirs`].
    pub fn resolve() -> Result<Self, PathsError> {
        if let Some(dir) = env::var_os(DATA_DIR_ENV).filter(|value| !value.is_empty()) {
            return Ok(Self::with_root(PathBuf::from(dir)));
        }

        let local_app_data = env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .ok_or(PathsError::MissingLocalAppData)?;

        Ok(Self::with_root(PathBuf::from(local_app_data).join("Flint")))
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// User-editable configuration files. Ordinary settings live in the database instead
    /// (spec §14); this is for the cases where a file is genuinely the better format.
    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    /// Rotating logs. Written here rather than next to the executable so an install under
    /// Program Files stays writable.
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Installed extension packages, one directory per extension.
    pub fn extensions_dir(&self) -> PathBuf {
        self.root.join("extensions")
    }

    /// Regenerable data only — artwork, icons, marketplace responses. Deleting this must never
    /// lose user state.
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// The primary SQLite database.
    pub fn database_file(&self) -> PathBuf {
        self.root.join("flint.db")
    }

    /// Creates every directory Flint expects to exist. Idempotent.
    pub fn ensure_dirs(&self) -> Result<(), PathsError> {
        for dir in [
            self.root.clone(),
            self.config_dir(),
            self.logs_dir(),
            self.extensions_dir(),
            self.cache_dir(),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|source| PathsError::CreateDir { path: dir, source })?;
        }

        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn every_path_sits_under_the_root() {
        let paths = AppPaths::with_root(PathBuf::from(r"C:\example"));

        for path in [
            paths.config_dir(),
            paths.logs_dir(),
            paths.extensions_dir(),
            paths.cache_dir(),
            paths.database_file(),
        ] {
            assert!(
                path.starts_with(paths.root()),
                "{} escaped the root",
                path.display()
            );
        }
    }

    #[test]
    fn ensure_dirs_is_idempotent() {
        let root = std::env::temp_dir().join(format!("flint-paths-{}", std::process::id()));
        let paths = AppPaths::with_root(root.clone());

        paths.ensure_dirs().expect("first call should create dirs");
        paths.ensure_dirs().expect("second call should be a no-op");

        assert!(paths.cache_dir().is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }
}
