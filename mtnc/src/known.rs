//! The compiler-known names (Document 15 §8.4; Phase 14 M2): the one place that lists every name the
//! compiler itself gives a meaning to, taken from what `types.rs`, `codegen/` and the prelude in `driver.rs`
//! recognise today. These names stay global: they work in every module without `use`, a module (file,
//! directory, inline `mod`) or an imported package may not be named like one of them ("reserved name"),
//! and a *user item* declared with such a name keeps today's behaviour inside its own module.
//!
//! The list is also written into PROGRESS.md; `tests/phase14_m2.rs` checks that the two agree.

/// Functions and namespaces (lowercase / camelCase words).
pub const KNOWN_FUNCTIONS: &[&str] = &[
    "print", "println", "eprint", "eprintln", // libc-backed output intrinsics (codegen/print.rs)
    "thread",                                  // the `thread::spawnOS` namespace
    "channel", "channelUnbounded",             // channel constructors
    "join",                                    // `join(f1, f2, ...)`
    "yieldNow", "sleepMs",                     // temporary runtime leaf futures (Phases 16/22)
    "pinToCore",
    "sizeOf", "alignOf",
    "alloc", "dealloc", "copy", "copyNonOverlapping", "dropInPlace", // raw memory helpers (Document 23 §17.13)
    "drop", "panic", "assert", "ensure",
];

/// Types, traits, enums and constructors (capitalised words).
pub const KNOWN_TYPES: &[&str] = &[
    "Atomic", "Ordering", "Box", "Rc", "Arc", "Weak", "Mutex", "RwLock", "Spinlock",
    "MutexGuard", "RwLockReadGuard", "RwLockWriteGuard", "SpinlockGuard",
    "Option", "Result", "Some", "None", "Ok", "Err",
    "Future", "Generator", "JoinHandle", "ActorRef", "Sender", "Receiver",
    "Allocator", "Drop",
    "String",
];

/// The primitive type names (the parser recognises them by text).
pub const PRIMITIVES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32", "f64", "bool", "char", "str", "String",
];

/// Names of compiler-internal helpers (never written by users; the prefix is reserved).
pub const INTERNAL_PREFIX: &str = "__";

pub fn is_compiler_known(name: &str) -> bool {
    KNOWN_FUNCTIONS.contains(&name) || KNOWN_TYPES.contains(&name) || name.starts_with(INTERNAL_PREFIX)
}

/// The sorted, deduplicated list (what PROGRESS.md prints).
pub fn all_sorted() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = KNOWN_FUNCTIONS.iter().chain(KNOWN_TYPES.iter()).copied().collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// A first path segment the compiler accepts without a declaration: primitives, `Self`, `self`, known names.
pub fn is_known_first_segment(name: &str) -> bool {
    is_compiler_known(name) || PRIMITIVES.contains(&name) || name == "Self" || name == "self"
}
