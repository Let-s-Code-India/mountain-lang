//! Phase 15 M1: the first `.wasm` (Document 21 §9.1, §9.4, §9.7, §9.8). `mtnc build|run --target wasm`, the output
//! files, print equality with the native binary (integers, bool, char, strings, floats), the loose examples on both
//! targets, panic / `Err` / trap behaviour. Wasm tests skip visibly when `clang`, `wasm-ld` or `node` is missing,
//! unless `MTN_REQUIRE_WASM=1` is set (CI sets it).
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn mtnc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mtnc"))
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// true when the wasm toolchain is there; otherwise the test says it is skipped (or fails under `MTN_REQUIRE_WASM=1`)
fn wasm_ready() -> bool {
    let missing: Vec<&str> = [("clang", ["clang-18", "clang"].iter().any(|c| have(c))), ("wasm-ld", ["wasm-ld-18", "wasm-ld"].iter().any(|c| have(c))), ("node", have("node"))]
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(n, _)| *n)
        .collect();
    if missing.is_empty() {
        return true;
    }
    if std::env::var("MTN_REQUIRE_WASM").map(|v| v == "1").unwrap_or(false) {
        panic!("MTN_REQUIRE_WASM=1 but these tools are missing: {}", missing.join(", "));
    }
    eprintln!("SKIPPED (wasm tools missing: {}) — set MTN_REQUIRE_WASM=1 to make this an error", missing.join(", "));
    false
}

#[derive(Debug, PartialEq)]
struct Run {
    out: Vec<u8>,
    err: Vec<u8>,
    code: i32,
}

fn run_of(o: Output) -> Run {
    Run { out: o.stdout, err: o.stderr, code: o.status.code().unwrap_or(-1) }
}

fn run_file(f: &Path, wasm: bool) -> Run {
    let mut c = mtnc();
    c.arg("run").arg(f);
    if wasm {
        c.args(["--target", "wasm"]);
    }
    run_of(c.output().unwrap())
}

fn src_file(dir: &Path, name: &str, src: &str) -> PathBuf {
    let f = dir.join(name);
    fs::write(&f, src).unwrap();
    f
}

/// native and wasm must agree on stdout, stderr and the exit code
fn same_on_both(src: &str) -> Run {
    let d = common::TempDir::new("p15m1");
    let f = src_file(&d.path, "t.mtn", src);
    let n = run_file(&f, false);
    let w = run_file(&f, true);
    assert_eq!(String::from_utf8_lossy(&n.out), String::from_utf8_lossy(&w.out), "stdout differs\n{}", src);
    assert_eq!(String::from_utf8_lossy(&n.err).replace("no executable produced", "no module produced"), String::from_utf8_lossy(&w.err), "stderr differs\n{}", src);
    assert_eq!(n.code, w.code, "exit code differs\n{}", src);
    w
}

fn wasm_only(src: &str) -> Run {
    let d = common::TempDir::new("p15m1w");
    let f = src_file(&d.path, "t.mtn", src);
    run_file(&f, true)
}

// ---------------------------------------------------------------------------------------------------------------

#[test]
fn hello_runs_on_wasm() {
    if !wasm_ready() {
        return;
    }
    let r = wasm_only("fn main() { println(\"Hello, Mountain!\"); }");
    assert_eq!(String::from_utf8_lossy(&r.out), "Hello, Mountain!\n");
    assert_eq!(r.code, 0);
}

#[test]
fn build_writes_the_four_files_into_the_chosen_directory() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m1b");
    let f = src_file(&d.path, "hello.mtn", "fn main() { println(\"hi\"); }");
    let out = d.path.join("outdir");
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "-o"]).arg(&out).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    for n in ["hello.wasm", "hello.js", "hello.d.ts", "package.json"] {
        assert!(out.join(n).is_file(), "missing {}", n);
    }
    assert_eq!(fs::read_to_string(out.join("package.json")).unwrap().trim(), "{\"type\":\"module\"}");
    let bytes = fs::read(out.join("hello.wasm")).unwrap();
    assert_eq!(&bytes[..4], b"\0asm");
    // the module is the file `node hello.js` runs
    let r = Command::new("node").arg(out.join("hello.js")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&r.stdout), "hi\n");
    assert!(r.status.success());
}

#[test]
fn default_output_directory_of_a_loose_file_is_stem_dash_wasm() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m1d");
    let f = src_file(&d.path, "prog.mtn", "fn main() { println(1); }");
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(d.path.join("prog-wasm").join("prog.wasm").is_file());
}

#[test]
fn default_output_directory_of_a_package() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m1p");
    fs::write(d.path.join("mountain.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(d.path.join("main.mtn"), "fn main() { println(\"pkg\"); }").unwrap();
    let o = mtnc().arg("build").arg(&d.path).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(d.path.join("target/wasm/demo/demo.wasm").is_file());
    let r = mtnc().arg("run").arg(&d.path).args(["--target", "wasm"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&r.stdout), "pkg\n");
}

#[test]
fn run_leaves_no_temporary_files_behind() {
    if !wasm_ready() {
        return;
    }
    // the child gets its own TMPDIR, which must be empty again afterwards (also after a panic)
    let tmp = common::TempDir::new("p15m1tmp");
    let work = common::TempDir::new("p15m1w2");
    for (i, body) in ["println(2);", "panic(\"x\");"].iter().enumerate() {
        let f = src_file(&work.path, &format!("t{}.mtn", i), &format!("fn main() {{ {} }}", body));
        let _ = mtnc().arg("run").arg(&f).args(["--target", "wasm"]).env("TMPDIR", &tmp.path).output().unwrap();
    }
    let left: Vec<_> = fs::read_dir(&tmp.path).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "left behind: {:?}", left);
}

#[test]
fn emit_ir_for_wasm_shows_the_wasm_triple() {
    let d = common::TempDir::new("p15m1i");
    let f = src_file(&d.path, "t.mtn", "fn main() { println(1); }");
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "--emit-ir"]).output().unwrap();
    let t = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(t.contains("wasm32-unknown-unknown"), "{}", t);
    assert!(t.contains("@__mtn_main"), "the wasm entry point is __mtn_main");
}

#[test]
fn a_check_error_stops_the_wasm_build_without_output() {
    let d = common::TempDir::new("p15m1e");
    let f = src_file(&d.path, "t.mtn", "fn main() { let x: i32 = \"s\"; }");
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success());
    assert!(!d.path.join("t-wasm").exists(), "no output directory after a failed build");
}

// ---------------------------------------------------------------------------------------------------------------
// print equality
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn integers_of_every_width_print_alike() {
    if !wasm_ready() {
        return;
    }
    let src = r#"
fn main() {
    let a: i8 = -128; println(a); let a: i8 = 127; println(a); let b: u8 = 255; println(b); let b: u8 = 0; println(b);
    let c: i16 = -32768; println(c); let c: i16 = 32767; println(c); let d: u16 = 65535; println(d);
    let e: i32 = -2147483648; println(e); let e: i32 = 2147483647; println(e); let f: u32 = 4294967295; println(f);
    let g: i64 = -9223372036854775808; println(g); let g: i64 = 9223372036854775807; println(g); let h: u64 = 18446744073709551615; println(h);
    let a: isize = -2147483648; println(a);
    let b: usize = 4294967295; println(b);
    println(true); println(false);
    print(1); print(2); println(3);
    eprintln(-7); eprint(8); eprintln(true);
}
"#;
    let r = same_on_both(src);
    assert_eq!(r.code, 0);
}

#[test]
fn chars_and_strings_print_alike() {
    if !wasm_ready() {
        return;
    }
    let src = "fn main() {\n  println('a'); println('é'); println('€'); println('😀'); print('x'); println('\\n');\n  println(\"plain\"); println(\"héllo wörld — ✓ 😀\"); println(\"\"); print(\"no newline\"); println(\"\");\n  let s = String::from(\"owned\"); println(s); eprintln(\"to stderr é\");\n}\n";
    same_on_both(src);
}

#[test]
fn i128_arithmetic_matches_native() {
    if !wasm_ready() {
        return;
    }
    // printing 128-bit integers is gated until Phase 16, so results are narrowed and compared through `as`
    let src = r#"
fn mul(a: i128, b: i128) -> i128 { a * b }
fn main() {
    let a: i128 = 123456789012345678901234567;
    let b: i128 = 987654321;
    println((mul(a, b) % 1000000007) as i64);
    println((a / b) as i64);
    println((a % b) as i64);
    println(((a << 7) >> 3) as i64);
    let c: u128 = 340282366920938463463374607431768211455;
    println((c / 3) as u64);
    println((c % 1000003) as u64);
    println((c >> 100) as u64);
    println((a as f64) > 1.0e26);
    let f: f64 = 1.5e30;
    println((f as i128 / 1000000000000000000000) as i64);
    println((c as f64));
    println(((0 - a) as f64));
    println((f as u128 % 1000003) as u64);
}
"#;
    same_on_both(src);
}

#[test]
fn float_formats_match_c_printf_g_on_special_values() {
    if !wasm_ready() {
        return;
    }
    let src = r#"
fn main() {
    let z = 0.0;
    println(1234565.0); println(1234575.0); println(0.5e-310); println(5e-324);
    println(1.0 / z); println(-1.0 / z); println(z / z); println(-(z / z)); println(-z); println(z);
    println(100000.0); println(1e-5); println(0.0001); println(999999.5); println(9999995.0);
    println(2.5f32); println(0.1f32); println(16777216.0f32);
    println(1.0e300 * 1.0e300); println(1.7976931348623157e308); println(2.2250738585072014e-308);
    println(123456.5); println(123457.5); println(0.000123456789); println(1e100);
}
"#;
    same_on_both(src);
}

/// A tiny deterministic generator (no crates): xorshift64*.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
}

fn lit(v: f64) -> String {
    // Rust's `{:e}` is the shortest text that reads back exactly; Mountain literals need a `.` in the mantissa
    let s = format!("{:e}", v.abs());
    let (m, e) = s.split_once('e').unwrap();
    let m = if m.contains('.') { m.to_string() } else { format!("{}.0", m) };
    let body = format!("{}e{}", m, e);
    if v.is_sign_negative() {
        format!("-{}", body)
    } else {
        body
    }
}

#[test]
fn ten_thousand_floats_print_alike() {
    if !wasm_ready() {
        return;
    }
    let mut vals: Vec<f64> = Vec::new();
    let mut rng = Rng(0x9E3779B97F4A7C15);
    // random bit patterns (finite only; infinities and NaN are covered below)
    while vals.len() < 3000 {
        let v = f64::from_bits(rng.next());
        if v.is_finite() {
            vals.push(v);
        }
    }
    // random "ordinary" magnitudes
    for _ in 0..2000 {
        let m = (rng.next() % 2_000_000_000) as f64 / 1000.0;
        let e = (rng.next() % 40) as i32 - 20;
        vals.push(m * 10f64.powi(e));
    }
    // exact ties at the 6th digit: n + 0.5 for 7-digit numbers, scaled by powers of two (exact)
    for i in 0..1500u64 {
        let n = 1_000_000 + (rng.next() % 9_000_000);
        vals.push(n as f64 + if i % 2 == 0 { 0.0 } else { 0.5 });
        vals.push((n as f64) / 1024.0);
        vals.push((n as f64) * 1024.0);
    }
    vals.push(1234565.0);
    // subnormals
    for _ in 0..800 {
        vals.push(f64::from_bits(rng.next() & 0x000F_FFFF_FFFF_FFFF));
    }
    vals.push(5e-324);
    vals.push(f64::MIN_POSITIVE);
    vals.push(f64::MAX);
    // powers of ten, and their neighbours
    for e in -320..=308 {
        let v: f64 = format!("1e{}", e).parse().unwrap();
        vals.push(v);
        for w in [v * 9.999995, v * 0.999999] {
            if w.is_finite() {
                vals.push(w);
            }
        }
    }
    vals.push(0.0);
    vals.push(-0.0);
    // random signs
    for v in vals.iter_mut() {
        if rng.next() % 3 == 0 {
            *v = -*v;
        }
    }
    assert!(vals.len() >= 10_000, "only {} values", vals.len());
    // the program: chunks of 500 literals per function, each printing its array, then the special values
    let mut src = String::new();
    let chunks: Vec<&[f64]> = vals.chunks(500).collect();
    for (k, c) in chunks.iter().enumerate() {
        let items: Vec<String> = c.iter().map(|v| lit(*v)).collect();
        src.push_str(&format!("fn part{}() {{\n    let a: [f64; {}] = [{}];\n    let mut i = 0;\n    while i < {} {{ println(a[i]); println(a[i] as f32); i += 1; }}\n}}\n", k, c.len(), items.join(", "), c.len()));
    }
    src.push_str("fn main() {\n    let z = 0.0;\n    println(1.0 / z); println(-1.0 / z); println(z / z); println(-(z / z)); println(-z);\n");
    for k in 0..chunks.len() {
        src.push_str(&format!("    part{}();\n", k));
    }
    src.push_str("}\n");
    let r = same_on_both(&src);
    let lines = String::from_utf8_lossy(&r.out).lines().count();
    assert!(lines >= 20_000, "{} lines", lines);
}

#[test]
fn float_remainder_and_pow_match_native() {
    if !wasm_ready() {
        return;
    }
    let src = r#"
fn main() {
    println(7.5 % 2.0); println(-7.5 % 2.0); println(1.0e10 % 3.7); println(5.5 % -2.5); println(0.3 % 0.1);
    println(2.0 ** 10.0); println(2.0 ** 0.5); println(10.0 ** -3.0); println(2.0 ** -1074.0); println(2.0 ** 1023.0);
    println(1.5 ** 7.0); println(0.1 ** 3.0); println(9.0 ** 0.5); println(27.0 ** 0.3333333333333333);
    println((-2.0) ** 3.0); println((-8.0) ** 2.0); println(1.0000001 ** 1000000.0); println(3.0 ** 100.0);
    println(7.0 ** 0.0); println(0.0 ** 2.0); println(2.0 ** 1024.0); println(2.0 ** -1080.0);
}
"#;
    same_on_both(src);
}

// ---------------------------------------------------------------------------------------------------------------
// behaviour: loops, calculator, panic, Err, traps
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn programs_with_loops_arrays_and_structs_match() {
    if !wasm_ready() {
        return;
    }
    let src = r#"
struct P { x: i32, y: i32 }
fn fib(n: u32) -> u64 { if n < 2 { n as u64 } else { fib(n - 1) + fib(n - 2) } }
fn main() {
    let mut a: [u32; 64] = [0; 64];
    let mut i = 0;
    while i < 64 { a[i] = (i * i) as u32; i += 1; }
    let mut sum: u64 = 0;
    for v in a { sum += v as u64; }
    println(sum);
    println(fib(25));
    let p = P { x: 3, y: -4 };
    println(p.x * p.y);
    let s = String::from("wasm");
    println(s);
    let mut n = 1u64; let mut k = 0;
    while k < 20 { n = n * 3 + 1; k += 1; }
    println(n);
}
"#;
    same_on_both(src);
}

#[test]
fn panic_exits_101_with_the_same_message() {
    if !wasm_ready() {
        return;
    }
    let r = same_on_both("fn main() { println(\"before\"); panic(\"boom\"); }");
    assert_eq!(r.code, 101);
    assert!(String::from_utf8_lossy(&r.err).starts_with("thread 'main' panicked: boom"));
}

#[test]
fn index_out_of_bounds_and_overflow_panic_alike() {
    if !wasm_ready() {
        return;
    }
    let r = same_on_both("fn main() { let a = [1, 2, 3]; let mut i = 0; while i < 5 { println(a[i]); i += 1; } }");
    assert_eq!(r.code, 101);
    let r = same_on_both("fn main() { let mut x: u8 = 250; let mut i = 0; while i < 10 { x += 1; println(x); i += 1; } }");
    assert_eq!(r.code, 101);
    let r = same_on_both("fn main() { let a = 10; let b = a - 10; println(a / b); }");
    assert_eq!(r.code, 101);
}

#[test]
fn main_returning_err_exits_with_1() {
    if !wasm_ready() {
        return;
    }
    let r = same_on_both("fn run(n: i32) -> Result<(), String> { if n > 2 { return Err(String::from(\"too big\")); } Ok(()) }\nfn main() -> Result<(), String> { println(\"start\"); run(5)?; println(\"unreachable\"); Ok(()) }");
    assert_eq!(r.code, 1);
    let r = same_on_both("fn main() -> Result<(), String> { println(\"fine\"); Ok(()) }");
    assert_eq!(r.code, 0);
}

#[test]
fn deep_recursion_is_a_stack_overflow_panic_in_debug_and_release() {
    if !wasm_ready() {
        return;
    }
    // `n - f(n - 1)` cannot be turned into a loop by the optimizer; 100 million frames is far beyond any limit
    let src = "fn f(n: u64) -> u64 { if n == 0 { 0 } else { n - f(n - 1) } }\nfn main() { println(f(100000000)); }";
    let d = common::TempDir::new("p15m1so");
    let f = src_file(&d.path, "t.mtn", src);
    for release in [false, true] {
        let mut c = mtnc();
        c.arg("run").arg(&f).args(["--target", "wasm"]);
        if release {
            c.arg("--release");
        }
        let r = run_of(c.output().unwrap());
        assert_eq!(r.code, 101, "release={}: {}", release, String::from_utf8_lossy(&r.err));
        assert_eq!(String::from_utf8_lossy(&r.err), "thread 'main' panicked: stack overflow\n", "release={}", release);
        assert!(r.out.is_empty());
    }
    // a moderately deep recursion is fine (the limit is the JavaScript engine's own stack, Document 21 §9.8)
    let r = wasm_only("fn f(n: u64) -> u64 { if n == 0 { 0 } else { 1 + f(n - 1) } }\nfn main() { println(f(1000)); }");
    assert_eq!(String::from_utf8_lossy(&r.out), "1000\n");
}

#[test]
fn heap_use_grows_the_memory() {
    if !wasm_ready() {
        return;
    }
    // 12 MiB initial memory: 1500 boxes of 16 KiB are 24 MB if nothing were reused; the allocator reuses, so this checks live reuse
    let src = r#"
fn main() {
    let mut total: u64 = 0;
    let mut i = 0;
    while i < 1500 {
        let b = Box::new([7; 4096]);
        let a = *b;
        total += a[100] as u64;
        i += 1;
    }
    println(total);
}
"#;
    let r = same_on_both(src);
    assert_eq!(String::from_utf8_lossy(&r.out), "10500\n");
}

// ---------------------------------------------------------------------------------------------------------------
// the examples
// ---------------------------------------------------------------------------------------------------------------

/// The one package that needs OS threads (`thread::spawnOS`, Phase 22); everything else runs on wasm since M6.
const NEEDS_M6: &[&str] = &["packages/concurrent_pipeline"];

/// Runs every unit on both targets (4 at a time) and returns the descriptions of the ones that differ.
fn differing_units(units: &[PathBuf]) -> Vec<String> {
    let failures = std::sync::Mutex::new(Vec::<String>::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if i >= units.len() {
                    break;
                }
                let f = &units[i];
                let n = run_file(f, false);
                let w = run_file(f, true);
                if n != w {
                    failures.lock().unwrap().push(format!("{}: native exit {} / wasm exit {}\n  wasm stderr: {}", f.display(), n.code, w.code, String::from_utf8_lossy(&w.err)));
                }
            });
        }
    });
    failures.into_inner().unwrap()
}

#[test]
fn every_loose_example_prints_the_same_on_both_targets() {
    if !wasm_ready() {
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().map(|x| x == "mtn").unwrap_or(false)).collect();
    files.sort();
    assert!(files.len() >= 40, "found {} examples", files.len());
    let f = differing_units(&files);
    assert!(f.is_empty(), "examples that differ:\n{}", f.join("\n"));
}

#[test]
fn the_memory_examples_and_the_packages_print_the_same_on_both_targets() {
    if !wasm_ready() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let skip = |p: &Path| NEEDS_M6.iter().any(|n| p.ends_with(n));
    let mut units: Vec<PathBuf> = Vec::new();
    for e in fs::read_dir(root.join("memory")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().map(|x| x == "mtn").unwrap_or(false) && !skip(&p) {
            units.push(p);
        }
    }
    for e in fs::read_dir(root.join("packages")).unwrap() {
        let p = e.unwrap().path();
        // libraries (lib.mtn) have no `main`; their wasm module is M3
        if p.is_dir() && p.join("main.mtn").is_file() && !skip(&p) {
            units.push(p);
        }
    }
    units.sort();
    assert!(units.len() >= 20, "found {} units", units.len());
    let f = differing_units(&units);
    assert!(f.is_empty(), "units that differ:\n{}", f.join("\n"));
}

#[test]
fn the_concurrency_examples_that_need_no_scheduler_match_too() {
    if !wasm_ready() {
        return;
    }
    // generators and closures and the single-thread atomics already run on wasm; the rest waits for M6 (or Phase 22)
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/concurrency");
    let names = ["atomic_ops", "atomic_pointer", "closures_basic", "closures_once", "closures_ownership", "generators_drops", "generators_fibonacci"];
    let units: Vec<PathBuf> = names.iter().map(|n| root.join(format!("{}.mtn", n))).collect();
    let f = differing_units(&units);
    assert!(f.is_empty(), "units that differ:\n{}", f.join("\n"));
}

#[test]
fn programs_that_need_the_scheduler_get_one_clear_message_not_a_linker_error() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/concurrency");
    for (file, needle) in [
        ("os_threads.mtn", "`thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)"),
    ] {
        let d = common::TempDir::new("p15m1gate");
        let o = mtnc().arg("build").arg(root.join(file)).args(["--target", "wasm", "-o"]).arg(&d.path).output().unwrap();
        let t = String::from_utf8_lossy(&o.stderr);
        if !wasm_ready_quiet() {
            continue; // without clang the build stops earlier with the tool message
        }
        assert!(!o.status.success());
        assert!(t.contains(needle), "{}: {}", file, t);
        assert!(!t.contains("undefined symbol") && !t.contains("wasm-ld"), "{}: raw linker error: {}", file, t);
    }
}

fn wasm_ready_quiet() -> bool {
    have("node") && ["clang-18", "clang"].iter().any(|c| have(c)) && ["wasm-ld-18", "wasm-ld"].iter().any(|c| have(c))
}

// ---------------------------------------------------------------------------------------------------------------
// tools
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn a_missing_tool_is_named_in_the_message() {
    let d = common::TempDir::new("p15m1t");
    let f = src_file(&d.path, "t.mtn", "fn main() { println(1); }");
    // an empty PATH: none of clang, wasm-ld and node can be found
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm"]).env("PATH", d.path.to_str().unwrap()).output().unwrap();
    assert!(!o.status.success());
    let t = String::from_utf8_lossy(&o.stderr);
    assert!(t.contains("clang") && t.contains("apt install clang-18 lld-18"), "{}", t);
    assert!(!d.path.join("t-wasm").exists());
}

#[test]
fn check_for_wasm_needs_no_external_tool() {
    let d = common::TempDir::new("p15m1c");
    let f = src_file(&d.path, "t.mtn", "fn main() { println(1); }");
    let o = mtnc().arg("check").arg(&f).args(["--target", "wasm"]).env("PATH", d.path.to_str().unwrap()).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_closed_output_pipe_ends_the_program_quietly() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m1pipe");
    let f = src_file(&d.path, "t.mtn", "fn main() { let mut i = 0; while i < 200000 { println(i); i += 1; } }");
    let mut child = mtnc().arg("run").arg(&f).args(["--target", "wasm"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take()); // the reader goes away at once
    let o = child.wait_with_output().unwrap();
    assert!(!String::from_utf8_lossy(&o.stderr).contains("EPIPE"), "{}", String::from_utf8_lossy(&o.stderr));
}

// ---------------------------------------------------------------------------------------------------------------
// F1 (manager, 2026-12-19): every example of every directory must compile for wasm up to a VERIFIED LLVM module
// (no link, no run), whether or not it can already run there. Catches pointer-width mistakes in the code generator.
// ---------------------------------------------------------------------------------------------------------------

fn all_example_units() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut units = Vec::new();
    fn walk(dir: &Path, units: &mut Vec<PathBuf>, in_packages: bool) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                if in_packages {
                    units.push(p); // one package = one unit
                } else {
                    walk(&p, units, p.file_name().map(|n| n == "packages").unwrap_or(false));
                }
            } else if !in_packages && p.extension().map(|x| x == "mtn").unwrap_or(false) {
                units.push(p);
            }
        }
    }
    walk(&root, &mut units, false);
    units
}

#[test]
fn every_example_compiles_to_verified_wasm_ir() {
    let units = all_example_units();
    assert!(units.len() >= 80, "found only {} example units", units.len());
    let mut bad = Vec::new();
    for u in &units {
        let o = mtnc().arg("build").arg(u).args(["--target", "wasm", "--emit-ir"]).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        if err.contains("internal error") || err.contains("LLVM rejected") {
            bad.push(format!("{}: {}", u.display(), err.lines().next().unwrap_or("")));
        }
    }
    assert!(bad.is_empty(), "wasm IR is rejected for:\n{}", bad.join("\n"));
}

#[test]
fn lockfree_stack_is_rejected_on_wasm_because_its_literal_does_not_fit_a_32_bit_usize() {
    // The example has two problems on wasm: it needs OS threads (refused by the type check, M8: register 216) and its
    // 48-bit mask does not fit a 32-bit `usize`. The type check comes first, so the literal rule is tested on the
    // same constant in a program of its own; the example itself must still be refused.
    let f = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/concurrency/lockfree_stack.mtn");
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "--emit-ir"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("thread::spawnOS"), "{}", String::from_utf8_lossy(&o.stderr));
    let d = common::TempDir::new("p15m1lit");
    let lit = d.path.join("lit.mtn");
    fs::write(&lit, "const PTR_MASK: usize = 281474976710655; // 2^48 - 1\nfn main() { println(PTR_MASK); }\n").unwrap();
    let o = mtnc().arg("build").arg(&lit).args(["--target", "wasm", "--emit-ir"]).output().unwrap();
    let t = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success());
    assert!(t.contains("281474976710655") && t.contains("out of range for `usize`"), "{}", t);
}

/// Makes a silent skip visible: under `MTN_REQUIRE_WASM=1` (CI) a missing tool fails here by name; otherwise the
/// versions that were found are printed (shown by `cargo test -- --nocapture`, and by the smoke step of `ci.yml`).
#[test]
fn wasm_tools_are_present_when_required() {
    let version = |names: &[&str]| -> Option<String> {
        names.iter().find_map(|n| Command::new(n).arg("--version").output().ok().filter(|o| o.status.success()).map(|o| format!("{}: {}", n, String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").trim())))
    };
    let found = [("clang", version(&["clang-18", "clang"])), ("wasm-ld", version(&["wasm-ld-18", "wasm-ld"])), ("node", version(&["node"]))];
    let required = std::env::var("MTN_REQUIRE_WASM").map(|v| v == "1").unwrap_or(false);
    let missing: Vec<&str> = found.iter().filter(|(_, v)| v.is_none()).map(|(n, _)| *n).collect();
    if required {
        assert!(missing.is_empty(), "MTN_REQUIRE_WASM=1 but missing: {}", missing.join(", "));
    }
    for (n, v) in &found {
        eprintln!("{} -> {}", n, v.as_deref().unwrap_or("NOT FOUND"));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// F7 (manager, 2026-12-19): aggregates larger than 1 KiB never exist as LLVM SSA values (they crashed LLVM's
// instruction selection): they are moved with memmove, passed by pointer and returned through a hidden pointer.
// ---------------------------------------------------------------------------------------------------------------

/// `structs`: also the part with structs that hold a big array (three such structs alive at once)
fn big_program(n: usize, structs: bool) -> String {
    let head = format!(
        r#"
struct Big {{ id: i32, data: [i32; {n}], name: String }}
fn make(seed: i32) -> [i32; {n}] {{ [seed; {n}] }}
fn sum(a: [i32; {n}]) -> i64 {{
    let mut t: i64 = 0; let mut i = 0;
    while i < {n} {{ t += a[i] as i64; i += 1; }}
    t
}}
fn mk(id: i32) -> Big {{ Big {{ id: id, data: make(id), name: String::from("big") }} }}
fn total(b: Big) -> i64 {{ sum(b.data) + b.id as i64 }}
fn bump(a: [i32; {n}]) -> [i32; {n}] {{ let mut b = a; b[0] = 100; b }}
fn main() {{
    let a = make(3);
    println(sum(a));
    let r = bump(make(1));
    println(r[0]);
    println(r[{last}]);
    let b = Box::new(make(4));
    let c = *b;
    println(c[{last}]);
"#,
        n = n,
        last = n - 1
    );
    let st = r#"
    let x = mk(2);
    println(total(x));
    let arr = [mk(1), mk(5)];
    println(arr[1].data[7]);
    println(arr[0].name);
    let bb = Box::new(mk(6));
    println(bb.id);
"#;
    let tail = r#"
    let mut k = 0;
    let mut acc: i64 = 0;
    while k < 50 { let t = Box::new(make(k)); let u = *t; acc += u[3] as i64; k += 1; }
    println(acc);
}
"#;
    format!("{}{}{}", head, if structs { st } else { "" }, tail)
}

fn big_expected(n: usize, structs: bool) -> String {
    let st = format!("{}\n5\nbig\n6\n", 2 * n + 2);
    format!("{}\n100\n1\n4\n{}{}\n", 3 * n, if structs { st } else { String::new() }, (0..50).sum::<i32>())
}

#[test]
fn big_aggregates_work_on_native_in_debug_and_release() {
    // 262,144 bytes per array
    let src = big_program(65536, true);
    let d = common::TempDir::new("p15m1big");
    let f = src_file(&d.path, "t.mtn", &src);
    for release in [false, true] {
        let mut c = mtnc();
        c.arg("run").arg(&f);
        if release {
            c.arg("--release");
        }
        let r = run_of(c.output().unwrap());
        assert_eq!(r.code, 0, "release={}: {}", release, String::from_utf8_lossy(&r.err));
        assert_eq!(String::from_utf8_lossy(&r.out), big_expected(65536, true), "release={}", release);
    }
}

#[test]
fn big_aggregates_work_on_wasm() {
    if !wasm_ready() {
        return;
    }
    // The wasm stack is 10 MiB (Document 21 §9.8, v23) and an unoptimized build keeps every temporary alive at once, so:
    // release: 131,072-byte arrays (no structs) and 65,536-byte arrays inside structs; debug: 8 KiB arrays.
    let d = common::TempDir::new("p15m1bigw");
    let run = |name: &str, n: usize, structs: bool, release: bool| {
        let f = src_file(&d.path, name, &big_program(n, structs));
        let mut c = mtnc();
        c.arg("run").arg(&f).args(["--target", "wasm"]);
        if release {
            c.arg("--release");
        }
        let r = run_of(c.output().unwrap());
        assert_eq!(r.code, 0, "{} n={} release={}: {}", name, n, release, String::from_utf8_lossy(&r.err));
        assert_eq!(String::from_utf8_lossy(&r.out), big_expected(n, structs), "{} n={} release={}", name, n, release);
    };
    run("a.mtn", 32768, false, true);
    run("b.mtn", 16384, true, true);
    run("c.mtn", 2048, true, false);
}

#[test]
fn big_aggregate_boundary_sizes_behave_alike_on_both_targets() {
    if !wasm_ready() {
        return;
    }
    // just below and just above the 1 KiB threshold: both representations must agree
    for n in [255usize, 256, 257, 300] {
        let d = common::TempDir::new("p15m1thr");
        let f = src_file(&d.path, "t.mtn", &big_program(n, true));
        let a = run_file(&f, false);
        let w = run_file(&f, true);
        assert_eq!(a.code, 0, "{}", String::from_utf8_lossy(&a.err));
        assert_eq!(String::from_utf8_lossy(&a.out), big_expected(n, true), "n={}", n);
        assert_eq!(a, w, "n={}", n);
    }
}

#[test]
fn big_aggregates_are_dropped_and_do_not_leak() {
    // a struct holding a String and a big array: the String's buffer must be freed exactly once
    let src = r#"
struct Big { data: [i32; 20000], name: String }
fn mk(n: i32) -> Big { Big { data: [n; 20000], name: String::from("payload") } }
fn eat(b: Big) -> i32 { b.data[5] }
fn main() {
    let mut i = 0;
    let mut t = 0;
    while i < 200 { t += eat(mk(i)); let keep = Box::new(mk(i)); t += keep.data[1]; i += 1; }
    println(t);
}
"#;
    let d = common::TempDir::new("p15m1bigd");
    let f = src_file(&d.path, "t.mtn", src);
    let r = run_file(&f, false);
    assert_eq!(r.code, 0, "{}", String::from_utf8_lossy(&r.err));
    assert_eq!(String::from_utf8_lossy(&r.out), "39800\n");
    if wasm_ready() {
        let w = run_file(&f, true);
        assert_eq!(r, w);
    }
}

#[test]
fn small_aggregates_still_travel_as_values() {
    // the threshold keeps ordinary programs exactly as they were: a 3-field struct is still an SSA aggregate
    let d = common::TempDir::new("p15m1small");
    let f = src_file(&d.path, "t.mtn", "struct P { a: i32, b: i32, c: i32 }\nfn mk() -> P { P { a: 1, b: 2, c: 3 } }\nfn main() { let p = mk(); println(p.a + p.b + p.c); }");
    let o = mtnc().arg("build").arg(&f).arg("--emit-ir").output().unwrap();
    let ir = String::from_utf8_lossy(&o.stdout);
    assert!(ir.contains("define { i32, i32, i32 } @mtn_mk()"), "{}", ir);
    assert!(!ir.contains("llvm.memmove"), "no memmove for small values");
}

#[test]
fn overflowing_the_linear_memory_stack_traps_and_never_corrupts() {
    if !wasm_ready() {
        return;
    }
    // three live 4 MiB arrays cannot fit the 10 MiB stack: the stack is placed first in linear memory (`--stack-first`),
    // so running out of it is a trap, not silent damage to the program's data
    let src = r#"
fn make(s: i32) -> [i32; 1048576] { [s; 1048576] }
fn heavy() -> i32 {
    let a = make(1); let b = make(2); let c = make(3);
    a[1] + b[2] + c[3]
}
fn main() {
    println("start");
    println(heavy());
}
"#;
    let r = wasm_only(src);
    assert_eq!(r.code, 101, "{}", String::from_utf8_lossy(&r.err));
    assert_eq!(String::from_utf8_lossy(&r.out), "start\n");
    assert!(String::from_utf8_lossy(&r.err).starts_with("thread 'main' panicked: "), "{}", String::from_utf8_lossy(&r.err));
}
