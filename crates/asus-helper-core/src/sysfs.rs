// SPDX-License-Identifier: GPL-3.0-or-later

//! Rooted access to kernel pseudo-filesystems.
//!
//! All paths handed to [`SysFs`] are *virtual* absolute paths (`/sys/...`,
//! `/proc/...`). They are resolved below a root directory that defaults to `/`
//! and can be redirected with the `ASUS_HELPER_SYSFS_ROOT` environment variable.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// Environment variable that redirects every hardware path below a directory.
pub const ROOT_ENV: &str = "ASUS_HELPER_SYSFS_ROOT";

/// One write that went through [`SysFs::write`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRecord {
    pub path: String,
    pub value: String,
}

impl WriteRecord {
    pub fn new(path: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            value: value.into(),
        }
    }
}

/// Hook invoked around writes. Used by the fake firmware to emulate how the
/// real kernel drivers react (refusals, side effects on other attributes).
pub trait WriteHook: Send + Sync {
    /// Called before the value lands. An error aborts the write, exactly like
    /// a kernel `store` callback returning `-ERRNO`.
    fn before_write(&self, _fs: &SysFs, _path: &str, _value: &str) -> io::Result<()> {
        Ok(())
    }
    /// Called after the value has been stored.
    fn after_write(&self, _fs: &SysFs, _path: &str, _value: &str) {}
}

/// Handle on a (possibly redirected) filesystem root.
#[derive(Clone)]
pub struct SysFs {
    root: PathBuf,
    hook: Option<Arc<dyn WriteHook>>,
    log: Option<Arc<Mutex<Vec<WriteRecord>>>>,
}

impl std::fmt::Debug for SysFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SysFs")
            .field("root", &self.root)
            .field("hooked", &self.hook.is_some())
            .field("logging", &self.log.is_some())
            .finish()
    }
}

impl SysFs {
    /// The real machine.
    pub fn real() -> Self {
        Self::with_root("/")
    }

    /// Root taken from `ASUS_HELPER_SYSFS_ROOT`, falling back to the real machine.
    pub fn from_env() -> Self {
        match std::env::var_os(ROOT_ENV) {
            Some(root) if !root.is_empty() => Self::with_root(PathBuf::from(root)),
            _ => Self::real(),
        }
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            hook: None,
            log: None,
        }
    }

    /// Install a write hook (fake firmware emulation).
    pub fn with_hook(mut self, hook: Arc<dyn WriteHook>) -> Self {
        self.hook = Some(hook);
        self
    }

    /// Record every write so tests can assert on ordering.
    pub fn with_log(mut self) -> Self {
        self.log = Some(Arc::new(Mutex::new(Vec::new())));
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// True when operating on the real machine rather than a redirected tree.
    pub fn is_real(&self) -> bool {
        self.root == Path::new("/")
    }

    /// Map a virtual absolute path to its location below the root.
    pub fn resolve(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    pub fn exists(&self, path: &str) -> bool {
        self.resolve(path).exists()
    }

    pub fn is_dir(&self, path: &str) -> bool {
        self.resolve(path).is_dir()
    }

    /// Read a file and trim surrounding whitespace.
    pub fn read(&self, path: &str) -> Result<String> {
        fs::read_to_string(self.resolve(path))
            .map(|s| s.trim().to_string())
            .map_err(|e| Error::io(path, e))
    }

    /// Read a binary file (for example a HID report descriptor) verbatim.
    pub fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        fs::read(self.resolve(path)).map_err(|e| Error::io(path, e))
    }

    /// Like [`SysFs::read`] but swallowing every error.
    pub fn read_opt(&self, path: &str) -> Option<String> {
        self.read(path).ok()
    }

    pub fn read_i64(&self, path: &str) -> Result<i64> {
        let raw = self.read(path)?;
        raw.parse::<i64>()
            .map_err(|_| Error::Other(format!("{path}: expected a number, found {raw:?}")))
    }

    pub fn read_i64_opt(&self, path: &str) -> Option<i64> {
        self.read_i64(path).ok()
    }

    /// Whether the file carries any write permission bit. Used to tell
    /// read-only attributes apart without attempting a write.
    pub fn is_writable(&self, path: &str) -> bool {
        fs::metadata(self.resolve(path))
            .map(|m| m.permissions().mode() & 0o222 != 0)
            .unwrap_or(false)
    }

    /// Sorted names of the entries in a directory.
    pub fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        let mut names: Vec<String> = fs::read_dir(self.resolve(path))
            .map_err(|e| Error::io(path, e))?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        Ok(names)
    }

    /// Target of a symbolic link, verbatim.
    pub fn read_link(&self, path: &str) -> Option<String> {
        fs::read_link(self.resolve(path))
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
    }

    /// Write a value to an existing kernel file. Never creates files.
    pub fn write(&self, path: &str, value: &str) -> Result<()> {
        if let Some(hook) = &self.hook {
            hook.before_write(self, path, value)
                .map_err(|e| Error::io(path, e))?;
        }
        self.raw_write(path, value)
            .map_err(|e| Error::io(path, e))?;
        if let Some(log) = &self.log {
            log.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(WriteRecord::new(path, value));
        }
        if let Some(hook) = &self.hook {
            hook.after_write(self, path, value);
        }
        tracing::debug!(path, value, "sysfs write");
        Ok(())
    }

    /// Write only when the file currently holds a different value.
    /// Returns whether a write happened.
    pub fn write_if_changed(&self, path: &str, value: &str) -> Result<bool> {
        if let Ok(current) = self.read(path) {
            if current == value.trim() {
                return Ok(false);
            }
        }
        self.write(path, value)?;
        Ok(true)
    }

    /// Store a value without running hooks or logging. Intended for hooks
    /// and test fixtures; the daemon itself only uses [`SysFs::write`].
    pub fn raw_write(&self, path: &str, value: &str) -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(self.resolve(path))?;
        // A sysfs store must receive the whole value in a single write(2).
        file.write_all(value.as_bytes())?;
        Ok(())
    }

    /// Snapshot of the recorded writes (empty when logging is off).
    pub fn writes(&self) -> Vec<WriteRecord> {
        self.log
            .as_ref()
            .map(|l| l.lock().unwrap_or_else(|p| p.into_inner()).clone())
            .unwrap_or_default()
    }

    pub fn clear_writes(&self) {
        if let Some(log) = &self.log {
            log.lock().unwrap_or_else(|p| p.into_inner()).clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_below_root_and_never_creates_files() {
        let dir = tempfile::tempdir().unwrap();
        let fs = SysFs::with_root(dir.path()).with_log();
        assert!(!fs.is_real());
        assert_eq!(fs.resolve("/sys/a/b"), dir.path().join("sys/a/b"));

        // Missing files are an error rather than being created.
        assert!(fs.write("/sys/missing", "1").is_err());
        assert!(!dir.path().join("sys/missing").exists());
        assert!(fs.writes().is_empty());
    }

    #[test]
    fn write_if_changed_skips_identical_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sys")).unwrap();
        std::fs::write(dir.path().join("sys/value"), "10\n").unwrap();
        let fs = SysFs::with_root(dir.path()).with_log();

        assert!(!fs.write_if_changed("/sys/value", "10").unwrap());
        assert!(fs.writes().is_empty());
        assert!(fs.write_if_changed("/sys/value", "2").unwrap());
        // Truncation: "2" must not leave the tail of "10" behind.
        assert_eq!(fs.read("/sys/value").unwrap(), "2");
        assert_eq!(fs.writes(), vec![WriteRecord::new("/sys/value", "2")]);
    }

    #[test]
    fn hook_can_refuse_a_write() {
        struct Deny;
        impl WriteHook for Deny {
            fn before_write(&self, _: &SysFs, _: &str, _: &str) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(crate::error::EBUSY))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("v"), "1").unwrap();
        let fs = SysFs::with_root(dir.path()).with_hook(Arc::new(Deny));
        let err = fs.write("/v", "2").unwrap_err();
        assert_eq!(err.errno(), Some(crate::error::EBUSY));
        assert_eq!(fs.read("/v").unwrap(), "1");
    }
}
