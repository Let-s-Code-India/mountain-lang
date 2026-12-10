//! Shared helpers for the integration tests (Phase 14 M4, cleanup in M7): every test that needs a scratch directory
//! takes it from here, so the rules "unique per call (pid + counter), never reuses a stale directory, removed after
//! a passing test and kept after a failing one" live in one place.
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
    register(&dir);
    dir
}

// ---------------------------------------------------------------------------------------------------------
// Per-test cleanup. Every directory made by `fresh` / `unique_dir` / `TempDir` is remembered by the thread that
// made it (a test runs in its own thread) and removed when that thread ends, UNLESS the test failed: a panic hook
// marks the thread, and a failed test keeps its directories for debugging.
// ---------------------------------------------------------------------------------------------------------

struct Guard {
    dirs: std::cell::RefCell<Vec<PathBuf>>,
    failed: std::cell::Cell<bool>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.failed.get() && !std::thread::panicking() {
            for d in self.dirs.borrow().iter() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }
}

thread_local! {
    static GUARD: Guard = Guard { dirs: std::cell::RefCell::new(Vec::new()), failed: std::cell::Cell::new(false) };
}

static HOOK: std::sync::Once = std::sync::Once::new();

fn register(dir: &PathBuf) {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = GUARD.try_with(|g| g.failed.set(true));
            previous(info);
        }));
    });
    let _ = GUARD.try_with(|g| g.dirs.borrow_mut().push(dir.clone()));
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
