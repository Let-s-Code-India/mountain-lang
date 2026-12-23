//! The permanent size-differential matrix (Phase 15 M3 / G2). Every program of `tests/big_aggregate/` is written once
//! as a template (`const N: usize = 2048;`, `type Blk = [i64; N];`) and run with N = 8 (64 bytes: the old small path),
//! 128 (exactly 1024 bytes: the array is NOT big, but `Option<Blk>`, `Result<(), Blk>` and actor message records are),
//! 129 (just above the threshold) and 2048 (16 KiB), on native debug, native `--release`, wasm debug and wasm `--release`.
//! The output must equal the expected output at every size:
//!  - `programs/` (61 programs) have goldens made by the Phase 15 M1 compiler (before the large-aggregate ABI),
//!    `golden/<name>_N<N>.expected` = stdout, stderr, then `exit=<code>`;
//!  - `new/` programs print values that do not depend on N, with the expected output in `new/<name>.expected`.
//! On wasm, programs that need tasks, channels, locks or actors must give the one gate message (never an internal
//! error) until milestone M6, and their LLVM module must still verify (`build --emit-ir --target wasm`).
//! Source scan: the strings `internal error: LLVM rejected` and `large-aggregate lowering does not handle` (and any
//! `internal` message) must never appear in the output of any run.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

fn mtnc() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mtnc"));
    c.env("MTN_WORKERS", "1");
    c
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn wasm_ready() -> bool {
    let ok = ["clang-18", "clang"].iter().any(|c| have(c)) && ["wasm-ld-18", "wasm-ld"].iter().any(|c| have(c)) && have("node");
    if !ok {
        if std::env::var("MTN_REQUIRE_WASM").map(|v| v == "1").unwrap_or(false) {
            panic!("MTN_REQUIRE_WASM=1 but clang, wasm-ld or node is missing");
        }
        eprintln!("SKIPPED the wasm half of the matrix (wasm tools missing) — set MTN_REQUIRE_WASM=1 to make this an error");
    }
    ok
}

struct Case {
    name: String,
    path: PathBuf,
    /// golden file for a given N (None: the program prints the same at every N and `expected` holds the output)
    golden: Option<PathBuf>,
    expected: Option<String>,
}

fn cases() -> Vec<Case> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/big_aggregate");
    let mut v = Vec::new();
    for dir in ["programs", "new"] {
        let mut files: Vec<PathBuf> = fs::read_dir(root.join(dir)).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().map(|x| x == "mtn").unwrap_or(false)).collect();
        files.sort();
        for p in files {
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            if dir == "programs" {
                v.push(Case { name, path: p, golden: Some(root.join("golden")), expected: None });
            } else {
                let exp = fs::read_to_string(root.join("new").join(format!("{name}.expected"))).unwrap();
                v.push(Case { name, path: p, golden: None, expected: Some(exp) });
            }
        }
    }
    v
}

const SIZES: [usize; 4] = [8, 128, 129, 2048];

fn is_gate(err: &str) -> bool {
    err.starts_with("this program uses ") && err.contains("gets in Phase 15 milestone M6; build it with --target native for now") || err.starts_with("`thread::spawnOS` needs OS threads, which the wasm target does not have")
}

/// runs one program at one size in one mode; returns a description of the problem, if any
fn check(case: &Case, n: usize, wasm: bool, release: bool, scratch: &Path) -> Option<String> {
    let src = fs::read_to_string(&case.path).unwrap();
    assert!(src.contains("const N: usize = 2048;"), "{}: template line missing", case.name);
    let f = scratch.join("p.mtn");
    fs::write(&f, src.replace("const N: usize = 2048;", &format!("const N: usize = {n};"))).unwrap();
    let mut c = mtnc();
    c.arg("run").arg(&f);
    if wasm {
        c.args(["--target", "wasm"]);
    }
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    let (out, err, code) = (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string(), o.status.code().unwrap_or(-1));
    let label = format!("{} N={} {}{}", case.name, n, if wasm { "wasm" } else { "native" }, if release { " release" } else { " debug" });
    for bad in ["internal error: LLVM rejected", "large-aggregate lowering does not handle", "internal:"] {
        if out.contains(bad) || err.contains(bad) {
            return Some(format!("{label}: forbidden text `{bad}` in the output: {}", err.lines().next().unwrap_or("")));
        }
    }
    if wasm && code == 1 && out.is_empty() && is_gate(&err) {
        // the pre-M6 gate: the module itself must still be valid
        let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "--emit-ir"]).output().unwrap();
        if !o.status.success() {
            return Some(format!("{label}: gate, but the LLVM module does not verify: {}", String::from_utf8_lossy(&o.stderr)));
        }
        return None;
    }
    let want = match (&case.golden, &case.expected) {
        (Some(g), _) => {
            let g = fs::read_to_string(g.join(format!("{}_N{}.expected", case.name, n))).unwrap();
            // stdout then stderr then exit (the golden was made with 2>&1; none of the programs interleaves them)
            let got = format!("{out}{err}exit={code}\n");
            return if got == g { None } else { Some(format!("{label}: output differs\n--- want\n{g}--- got\n{got}")) };
        }
        (None, Some(e)) => e.clone(),
        _ => unreachable!(),
    };
    if out != want || code != 0 {
        return Some(format!("{label}: output differs (exit {code})\n--- want\n{want}--- got\n{out}{err}"));
    }
    None
}

fn run_matrix(wasm: bool, release: bool) {
    let cs = cases();
    assert!(cs.len() >= 70, "only {} programs", cs.len());
    let jobs: Vec<(usize, usize)> = (0..cs.len()).flat_map(|i| SIZES.iter().map(move |n| (i, *n))).collect();
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::<String>::new());
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 8);
    std::thread::scope(|s| {
        for w in 0..workers {
            let (cs, jobs, next, failures) = (&cs, &jobs, &next, &failures);
            s.spawn(move || {
                let d = common::TempDir::new(&format!("bigmx{w}"));
                loop {
                    let k = next.fetch_add(1, Ordering::SeqCst);
                    if k >= jobs.len() {
                        break;
                    }
                    let (i, n) = jobs[k];
                    if let Some(p) = check(&cs[i], n, wasm, release, &d.path) {
                        failures.lock().unwrap().push(p);
                    }
                }
            });
        }
    });
    let f = failures.into_inner().unwrap();
    assert!(f.is_empty(), "{} of {} runs differ:\n{}", f.len(), jobs.len(), f.join("\n"));
}

#[test]
fn big_aggregate_matrix_native_debug() {
    run_matrix(false, false);
}

#[test]
fn big_aggregate_matrix_native_release() {
    run_matrix(false, true);
}

#[test]
fn big_aggregate_matrix_wasm_debug() {
    if wasm_ready() {
        run_matrix(true, false);
    }
}

#[test]
fn big_aggregate_matrix_wasm_release() {
    if wasm_ready() {
        run_matrix(true, true);
    }
}

/// `lower_big_aggregates` handles load/store/insertvalue/extractvalue/select on big values, not phi. The four phi
/// nodes the code generator builds carry a pointer, a `usize`, a `bool` and an `i32` (checked when this test was
/// written); a fifth one must be checked for big values and then added here.
#[test]
fn no_new_phi_node_can_carry_a_big_aggregate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut count = 0;
    let mut files = vec![root.join("codegen.rs")];
    for f in fs::read_dir(root.join("codegen")).unwrap() {
        files.push(f.unwrap().path());
    }
    for p in files {
        count += fs::read_to_string(&p).unwrap().matches("build_phi").count();
    }
    assert_eq!(count, 4, "the number of `build_phi` calls changed: make sure no phi carries a big aggregate (or teach lower_big_aggregates about phi), then update this number");
}
