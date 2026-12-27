//! Phase 15 M3 follow-up (register 184): the exported `__stack_pointer` decides the WORDING of an out-of-bounds trap
//! (`stack overflow` when the linear stack was used up, `memory access out of bounds` otherwise), and the module's
//! export list is exactly the one of Document 21 §9.6.
mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn wasm_ready() -> bool {
    let ok = ["clang-18", "clang"].iter().any(|c| have(c)) && ["wasm-ld-18", "wasm-ld"].iter().any(|c| have(c)) && have("node");
    if !ok {
        if std::env::var("MTN_REQUIRE_WASM").map(|v| v == "1").unwrap_or(false) {
            panic!("MTN_REQUIRE_WASM=1 but clang, wasm-ld or node is missing");
        }
        eprintln!("SKIPPED (wasm tools missing) — set MTN_REQUIRE_WASM=1 to make this an error");
    }
    ok
}

fn build(src: &Path, out: &Path, release: bool) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mtnc"));
    c.arg("build").arg(src).args(["--target", "wasm", "-o"]).arg(out);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn node(script: &Path, arg: &Path) -> String {
    let o = Command::new("node").arg(script).arg(arg).output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(o.status.success() && out.contains("OK"), "node failed:\n{}\n{}", out, String::from_utf8_lossy(&o.stderr));
    out
}

const PROGRAM: &str = r#"
export fn peek(addr: usize) -> i32 { unsafe { let p = addr as *const i32; return *p; } }
fn frames(n: u64) -> u64 { let a: [u64; 2048] = [n; 2048]; if n == 0 { return a[3]; } return a[3] - frames(n - 1) + a[7]; }
export fn bigframe(n: u64) -> u64 { return frames(n); }
fn huge(n: u64) -> u64 { let a: [u64; 2000000] = [n; 2000000]; return a[n as usize] + a[7]; }
export fn hugeframe(n: u64) -> u64 { return huge(n); }
export fn idx(a: [i32], k: usize) -> i32 { return a[k]; }
fn main() { println("main ran"); }
"#;

// a binary whose `main` overflows the stack, and one whose `main` reads outside memory
const MAIN_OVERFLOW: &str = r#"
fn frames(n: u64) -> u64 { let a: [u64; 2048] = [n; 2048]; if n == 0 { return a[3]; } return a[3] - frames(n - 1) + a[7]; }
fn main() { let r = frames(2000); println(r); }
"#;
const MAIN_OOB: &str = r#"
fn main() { unsafe { let a: usize = 4294967292; let p = a as *const i32; let v = *p; println(v); } }
"#;

const HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const { instantiate, MountainTrap } = await import(pathToFileURL(process.argv[2]).href);
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const SO = "thread 'main' panicked: stack overflow";
const OOB = "thread 'main' panicked: memory access out of bounds";
async function trap(f, a, want) {
  const i = await instantiate();
  let e = null;
  try { i[f](...a); } catch (x) { e = x; }
  if (!(e instanceof MountainTrap)) fail(f + ': ' + (e && e.name) + ' ' + (e && e.message));
  if (e.message !== want) fail(f + ' said "' + e.message + '", wanted "' + want + '"');
  let e2 = null;
  try { i.idx([1], 0); } catch (x) { e2 = x; }
  if (!e2 || !/unusable after a panic or trap/.test(e2.message)) fail(f + ': instance still usable');
}
// (a) the linear stack runs out: many big frames, and ONE frame bigger than the whole stack (the stack pointer wraps)
await trap('bigframe', [2000n], SO);
await trap('hugeframe', [1n], SO);
// (b) a plain out-of-bounds access keeps its own wording (also the last bytes of memory, and a far address)
await trap('peek', [4294967292], OOB);
await trap('peek', [0x7fffff00], OOB);
// the ordinary Mountain index check is a panic, not a trap
{
  const i = await instantiate();
  let e = null; try { i.idx([1, 2, 3], 9); } catch (x) { e = x; }
  if (!e || e.name !== 'MountainPanic') fail('index panic: ' + (e && e.name));
}
// nothing wrong: addresses inside memory and a deep but fitting recursion are fine, with nothing left allocated
{
  const i = await instantiate();
  if (i.peek(64) !== 0 && typeof i.peek(64) !== 'number') fail('peek inside memory');
  if (i.bigframe(100n) === undefined || i.liveBytes() !== 0) fail('a fitting recursion');
}
console.log('OK');
"#;

const RUN_HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const { instantiate } = await import(pathToFileURL(process.argv[2]).href);
const i = await instantiate();
const code = await i.run();
if (code !== 101) { console.log('FAIL: exit code ' + code); process.exit(1); }
console.log('OK');
"#;

fn run_stack(release: bool) {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new(if release { "m3stack_rel" } else { "m3stack_dbg" });
    let src = d.path.join("p.mtn");
    fs::write(&src, PROGRAM).unwrap();
    let out = d.path.join("out");
    build(&src, &out, release);
    let h = d.path.join("h.mjs");
    fs::write(&h, HARNESS).unwrap();
    node(&h, &out.join("p.js"));
    // run(): the same two cases through `main`
    let rh = d.path.join("rh.mjs");
    fs::write(&rh, RUN_HARNESS).unwrap();
    for (name, text, kind) in [("so", MAIN_OVERFLOW, "overflow"), ("oob", MAIN_OOB, "oob")] {
        let s = d.path.join(format!("{name}.mtn"));
        fs::write(&s, text).unwrap();
        let o = d.path.join(format!("out_{name}"));
        build(&s, &o, release);
        let r = Command::new("node").arg(&rh).arg(o.join(format!("{name}.js"))).arg(kind).output().unwrap();
        let so = String::from_utf8_lossy(&r.stdout);
        let se = String::from_utf8_lossy(&r.stderr);
        let want = if kind == "overflow" { "thread 'main' panicked: stack overflow" } else { "thread 'main' panicked: memory access out of bounds" };
        assert!(r.status.success() && so.contains("OK") && se.contains(want), "run() {name}: {so}\n{se}");
    }
}

#[test]
fn a_used_up_linear_stack_says_stack_overflow_and_other_out_of_bounds_traps_do_not_debug() {
    run_stack(false);
}

#[test]
fn a_used_up_linear_stack_says_stack_overflow_and_other_out_of_bounds_traps_do_not_release() {
    run_stack(true);
}

// ------------------------------------------------------------------------------------------------ the export list

const EXPORT_HARNESS: &str = r#"
import fs from 'node:fs';
const m = new WebAssembly.Module(fs.readFileSync(process.argv[2]));
const got = WebAssembly.Module.exports(m).map((e) => e.name + ':' + e.kind).sort().join(' ');
const want = process.argv[3].split(' ').sort().join(' ');
if (got !== want) { console.log('FAIL:\ngot  ' + got + '\nwant ' + want); process.exit(1); }
console.log('OK');
"#;

#[test]
fn the_module_exports_exactly_the_documented_names() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("m3exports");
    let h = d.path.join("h.mjs");
    fs::write(&h, EXPORT_HARNESS).unwrap();
    let fixed = "memory:memory __mtn_alloc:function __mtn_dealloc:function __mtn_live_bytes:function __stack_pointer:global";
    let cases: [(&str, &str, &str); 4] = [
        // a plain program: no user export
        ("plain", "fn main() { println(\"hi\"); }\n", ""),
        // a program with exports
        ("withexp", "export fn add(a: i32, b: i32) -> i32 { return a + b; }\nexport fn shout(s: String) -> String { return s; }\nfn main() { println(\"hi\"); }\n", "add:function shout:function"),
        // a program with a helper that is not exported
 // imports add no export (M4)
        ("withimp", "#target(wasm) { import \"js\" fn jsLen(s: String) -> i32; import \"js:console\" fn log(s: String); }\nexport fn go(s: String) -> i32 { log(\"x\"); return jsLen(s); }\nfn main() { }\n", "go:function"),
        ("helper", "fn helper(a: i32) -> i32 { return a; }\nexport fn viaHelper(a: i32) -> i32 { return helper(a); }\nfn main() { }\n", "viaHelper:function"),
    ];
    for release in [false, true] {
        for (name, text, user) in cases {
            let s = d.path.join(format!("{name}.mtn"));
            fs::write(&s, text).unwrap();
            let o = d.path.join(format!("o_{name}_{release}"));
            build(&s, &o, release);
            let want = format!("{fixed} _start:function {user}");
            let r = Command::new("node").arg(&h).arg(o.join(format!("{name}.wasm"))).arg(want.trim()).output().unwrap();
            let so = String::from_utf8_lossy(&r.stdout);
            assert!(r.status.success() && so.contains("OK"), "{name} release={release}: {so}");
        }
    }
}

#[test]
fn a_library_module_has_no_start_export() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("m3libexports");
    let h = d.path.join("h.mjs");
    fs::write(&h, EXPORT_HARNESS).unwrap();
    let pkg = d.path.join("lib1");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("mountain.toml"), "[package]\nname = \"lib1\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(pkg.join("lib.mtn"), "export fn add(a: i32, b: i32) -> i32 { return a + b; }\n").unwrap();
    for release in [false, true] {
        let o = d.path.join(format!("o_{release}"));
        let mut c = Command::new(env!("CARGO_BIN_EXE_mtnc"));
        c.arg("build").arg(&pkg).args(["--target", "wasm", "-o"]).arg(&o);
        if release {
            c.arg("--release");
        }
        let r = c.output().unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let want = "memory:memory __mtn_alloc:function __mtn_dealloc:function __mtn_live_bytes:function __stack_pointer:global add:function";
        let r = Command::new("node").arg(&h).arg(o.join("lib1.wasm")).arg(want).output().unwrap();
        let so = String::from_utf8_lossy(&r.stdout);
        assert!(r.status.success() && so.contains("OK"), "library release={release}: {so}");
    }
}
