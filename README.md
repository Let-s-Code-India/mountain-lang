# Mountain (`mtnc`)

Compiler for the Mountain programming language. See `PROGRESS.md` (repo
root) for build status against the 25-phase roadmap (Document 25 of the
spec series).

## Status

Phases 1–12 are done and confirmed by CI. **Phase 13 (atomics, locks, channels, select) is implemented and
awaiting the manager's confirmation of a real CI log: `Drop`, raw-pointer methods, `dyn Trait<T>`,
`Rc<dyn T>`/`Arc<dyn T>`, `Atomic<T>` with memory orderings, `Spinlock`/`Mutex`/`RwLock`, `channel`,
`select`, `volatile`, and the lock-free stack and queue examples** (`mtnc --version` →
`mtnc 1.0.0-dev (Phase 13 — atomics, locks, channels, select)`). Runnable samples are in
`mtnc/examples/concurrency/` and `mtnc/examples/memory/`; `PROGRESS.md` has the full record,
`mtnc/runtime/mtn_rt.c` is the embedded C runtime that is linked into programs that use tasks, futures,
actors, locks or channels.
Phase 14 (modules and packages) is in progress: see the "Packages" section below. Not yet available (scheduled): `wasm32` (15), the standard library and prelude (16),
and the rest of the roadmap (Document 25 §2).

## Packages

A *package* is a directory with a `mountain.toml`. It is a **binary** if its root file is `main.mtn` (it has
`fn main`) or a **library** if it is `lib.mtn` (exactly one of the two). The recipe below is also run as a test
(`mtnc/tests/phase14_m6.rs` writes every block that has a `file=` mark into an empty directory and runs the
commands), so it is kept exact.

### A first package

```toml file=hello/mountain.toml
[package]
name = "hello"
version = "0.1.0"
```

```mountain file=hello/main.mtn
use greet::message;

fn main() {
    println(message(3));
}
```

Every other `.mtn` file is a **module** named by its path from the package root: `greet.mtn` is the module
`greet`, `net/client.mtn` is `net::client`. A directory is a namespace (a file with its name next to it is its
body). Two files may have the same name in different directories (`network/utils.mtn`, `parsing/utils.mtn`).

```mountain file=hello/greet.mtn
// private by default: only this module (and the modules written inside it) can use a private item
fn base() -> i32 { 40 }

pub fn message(n: i32) -> i32 { base() + n }

// `pub(package)`: visible everywhere in this package, never to another package
pub(package) fn internal() -> i32 { 1 }
```

Paths always start at the package root (there is no `self`, `super` or `crate`). `use a::b::c;` brings a name
into the module that writes it; `use a::b::c as d;` renames it; `pub use` re-exports it.

```
mtnc check hello      # parse, resolve, type check, borrow check; builds nothing
mtnc build hello      # writes hello/target/hello  (-o <file> chooses another place)
mtnc run hello        # builds into a temporary file, runs it, exits with the program's own exit code
```

`path` defaults to `.`, so inside the package directory plain `mtnc run` works. `mtnc build` of a library only
checks it (compiled library files, `.mtnlib`, come with Phase 24). `--release` optimises, `--emit-ir` prints the
LLVM IR instead of compiling, `mtnc --help` lists everything.

### Dependencies

A dependency is listed in `[dependencies]` under the dependency's **own package name**, with a `path` (a
directory) or a `git` URL (plus at most one of `rev`, `tag`, `branch`); an optional `version` is checked against
the dependency's own version (`"1.2"` means `>=1.2.0, <2.0.0`). The program then writes `import name;` and uses
only the `pub` items of that package (no transitive imports: list every package you use yourself). `import x as y;`
renames it in the module that writes it.

```toml file=bank/ledger/mountain.toml
[package]
name = "ledger"
version = "1.0.0"
```

```mountain file=bank/ledger/lib.mtn
pub struct Account { pub id: i32, balance: i32 }

pub fn open(id: i32) -> Account { Account { id: id, balance: 0 } }

pub fn deposit(a: Account, n: i32) -> Account { Account { id: a.id, balance: a.balance + n } }

pub fn balance(a: borrow Account) -> i32 { a.balance }
```

```toml file=bank/app/mountain.toml
[package]
name = "app"
version = "0.1.0"

[dependencies]
ledger = { path = "../ledger", version = "1.0" }
# ledger = { git = "https://example.org/you/ledger", tag = "v1.0.0" }
```

```mountain file=bank/app/main.mtn
import ledger;
use ledger::{open, deposit, balance};

fn main() {
    let a = deposit(open(7), 125);
    println(balance(borrow a));
}
```

Run `mtnc run bank/app`. The first build writes `bank/app/mountain.lock`, which records every package of the
build (git dependencies are pinned to one exact commit). **Commit the lock.** From then on the recorded versions
are used, and `--locked` (on `check`, `build`, `run`) makes any change to the lock an error instead of writing it,
which is what continuous integration should use. A package without dependencies has no lock file. Git
dependencies are cached in `$MTN_HOME/git` (default `~/.mountain/git`) and need the `git` program.

### Where Phase 14 stops

No package registry (`name = "1.2"` alone is an error; a registry is planned after Phase 25), no `.mtnlib`
files (Phase 24), no standard library paths such as `use std::io` (Phase 16), no WebAssembly `export`
(Phase 15), no workspaces, features, dev-dependencies or glob imports.

## Repository layout

```
.
├── PROGRESS.md                # phase-by-phase status, updated every phase
├── .github/workflows/ci.yml   # Phase 1 minimal CI (Ubuntu, build+test only)
└── mtnc/                      # the actual Rust cargo project
    ├── Cargo.toml
    ├── src/
    │   ├── lib.rs
    │   ├── main.rs             # CLI: mtnc build / mtnc check
    │   ├── token.rs
    │   ├── lexer.rs
    │   ├── manifest.rs
    │   └── diagnostics.rs
    ├── tests/
    │   └── integration.rs
    └── examples/
        └── hello.mtn           # smoke-test source used by CI
```

## Building locally (once you have Rust installed)

```bash
cd mtnc
cargo build
cargo test
cargo run -- check examples
```
