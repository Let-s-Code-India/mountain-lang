//! Shared helpers for the integration tests (Phase 14 M4): every test that needs a scratch directory takes it
//! from here, so the rule "unique per call (pid + counter) and never reuses a stale directory" lives in one place.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A new, empty directory `mtn_<tag>_<pid>_<n>` below the system temp directory.
pub fn unique_dir(tag: &str) -> PathBuf {
    fresh(std::env::temp_dir().join(format!("mtn_{}_{}_{}", tag, std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))))
}

/// Makes `dir` an existing, empty directory: a directory left by an earlier process with the same pid (pids are
/// reused) must not leak files into this test.
pub fn fresh(dir: PathBuf) -> PathBuf {
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A scratch directory that is removed when the guard is dropped after a passing test; after a failing test it
/// is kept (its path is in the panic output of the test) for debugging.
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        TempDir { path: unique_dir(tag) }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
