//! Phase 15 M7: `async` across the boundary (Document 21 §9.13): `export async fn` <-> `Promise`, `import "js" async fn`
//! as an awaitable future, scheduler pumping after every entry from JS, host promises in the deadlock rule, `run()`.
//! Wasm tests skip visibly when `clang`, `wasm-ld` or `node` is missing, unless `MTN_REQUIRE_WASM=1` is set.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn mtnc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mtnc"))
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
        eprintln!("SKIPPED (wasm tools missing) — set MTN_REQUIRE_WASM=1 to make this an error");
    }
    ok
}

/// builds `src` (text) as `<stem>.mtn` and returns the output directory
fn build(dir: &Path, stem: &str, src: &str, release: bool) -> PathBuf {
    let f = dir.join(format!("{stem}.mtn"));
    fs::write(&f, src).unwrap();
    let out = dir.join(format!("out_{stem}"));
    let mut c = mtnc();
    c.arg("build").arg(&f).args(["--target", "wasm", "-o"]).arg(&out);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "build failed: {}", String::from_utf8_lossy(&o.stderr));
    out
}

fn build_err(dir: &Path, stem: &str, src: &str) -> String {
    let f = dir.join(format!("{stem}.mtn"));
    fs::write(&f, src).unwrap();
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "-o"]).arg(dir.join(format!("out_{stem}"))).output().unwrap();
    assert!(!o.status.success(), "expected a compile error");
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// runs a Node script (an ES module) in `dir`; returns (stdout, stderr, exit code)
fn node(dir: &Path, script: &str) -> (String, String, i32) {
    let f = dir.join("client.mjs");
    fs::write(&f, script).unwrap();
    let o = Command::new("node").arg(&f).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string(), o.status.code().unwrap_or(-1))
}

const SHOP: &str = r#"pub struct LineItem { pub sku: String, pub qty: u32, pub price: f64 }
pub struct Order    { pub id: u32, pub items: [LineItem], pub note: Option<String> }
pub enum Status     { Pending, Paid, Shipped }
pub enum PayError   { Declined(String), Expired }

export fn total(order: Order, count: usize) -> f64 {
    let mut sum = 0.0;
    let mut i: usize = 0;
    while i < count { sum = sum + order.items[i].qty as f64 * order.items[i].price; i = i + 1; }
    return sum;
}

export fn pay(order: Order, digits: usize) -> Result<Status, PayError> {
    if digits < 4 { return Err(PayError::Declined(String::from("card too short"))); }
    return Ok(Status::Paid);
}

#target(wasm) {
    import "js:console" fn log(text: String);
    import "js" async fn fetchRate(currency: String) -> f64;
}

#target(wasm) {
    export async fn totalIn(order: Order, count: usize, currency: String) -> f64 {
        let rate = await fetchRate(currency);
        log(String::from("rate fetched"));
        return total(order, count) * rate;
    }
}
fn main() {}
"#;

/// The Phase 15 variant of Document 24 §7.5, verbatim; the expected output is the one printed in Document 24 §7.
#[test]
fn the_phase_15_variant_of_the_document_24_shop_example() {
    if !wasm_ready() {
        return;
    }
    for release in [false, true] {
        let d = common::TempDir::new("p15m7shop");
        build(&d.path, "shop", SHOP, release);
        let (out, err, code) = node(
            &d.path,
            r#"import { instantiate } from "./out_shop/shop.js";
const m = await instantiate({ js: { fetchRate: async (c) => 0.5 } });
const order = { id: 1, items: [{ sku: "A", qty: 2, price: 3.5 }], note: null };
console.log(m.total(order, 1));
console.log(await m.totalIn(order, 1, "EUR"));
try { m.pay(order, 2); } catch (e) { console.log(e.error); }
console.log(m.pay(order, 4));
console.log(m.liveBytes());
"#,
        );
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "7\nrate fetched\n3.5\n{ tag: 'Declined', _0: 'card too short' }\nPaid\n0\n", "release={release}");
    }
}

#[test]
fn the_declaration_file_of_async_exports_and_imports_passes_tsc_strict() {
    if !wasm_ready() || !have("tsc") {
        if !have("tsc") {
            eprintln!("note: `tsc` not found; the TypeScript check did not run");
        }
        return;
    }
    let d = common::TempDir::new("p15m7tsc");
    let out = build(&d.path, "shop", SHOP, false);
    let dts = fs::read_to_string(out.join("shop.d.ts")).unwrap();
    assert!(dts.contains("Promise<number>"), "{dts}");
    assert!(dts.contains("fetchRate?: (currency: string) => Promise<number> | number"), "{dts}");
    let client = out.join("client.ts");
    fs::write(
        &client,
        r#"import { instantiate, MountainError } from "./shop.js";
async function go(): Promise<number> {
  const m = await instantiate({ js: { fetchRate: async (c: string) => 0.5 } });
  const t: number = await m.totalIn({ id: 1, items: [], note: null }, 0, "EUR");
  return t;
}
void go;
void MountainError;
"#,
    )
    .unwrap();
    let bad = out.join("bad.ts");
    fs::write(&bad, "import { instantiate } from \"./shop.js\";\nasync function f() { const m = await instantiate(); const s: string = await m.totalIn({ id: 1, items: [], note: null }, 0, \"EUR\"); void s; }\nvoid f;\n").unwrap();
    let run_tsc = |file: &Path| Command::new("tsc").current_dir(&out).args(["--noEmit", "--strict", "--target", "es2022", "--module", "es2022", "--moduleResolution", "bundler", "--lib", "es2022,dom"]).arg(file).output().unwrap();
    let ok = run_tsc(&client);
    assert!(ok.status.success(), "tsc rejected the declaration file or a correct client:\n{}{}", String::from_utf8_lossy(&ok.stdout), String::from_utf8_lossy(&ok.stderr));
    assert!(!run_tsc(&bad).status.success(), "tsc accepted a client that treats the promise as a string");
}

const PROMISES: &str = r#"#target(wasm) {
    import "js" async fn fetchText(key: String) -> String;
    import "js" async fn delayed(ms: u64, v: i32) -> i32;
    import "js" async fn failing(v: i32) -> Result<i32, String>;
}
async fn racer(ms: u64, v: i32) -> i32 { return await delayed(ms, v); }
async fn main() {
    let t = await fetchText(String::from("a"));
    println(t);
    let a = spawn racer(60, 1);
    let b = spawn racer(10, 2);
    println(await b);
    println(await a);
    await sleepMs(15);
    match await failing(0) { Ok(v) => println(v), Err(e) => println(e) }
    match await failing(3) { Ok(v) => println(v), Err(e) => println(e) }
    println("end");
}
"#;

#[test]
fn awaiting_a_promise_a_timer_two_racing_tasks_and_a_rejection_in_main() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7run");
    build(&d.path, "p", PROMISES, false);
    let imports = r#"{ js: {
  fetchText: async (k) => "got " + k,
  delayed: (ms, v) => new Promise((r) => setTimeout(() => r(v), Number(ms))),
  failing: (v) => (v === 0 ? Promise.reject(new MountainError("zero")) : v),
} }"#;
    let (out, err, code) = node(&d.path, &format!("import {{ instantiate, MountainError }} from \"./out_p/p.js\";\nconst m = await instantiate({imports});\nconst code = await m.run();\nprocess.stderr.write(\"LIVE \" + m.liveBytes() + \"\\n\");\nprocess.exit(code);\n"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "got a\n2\n1\nzero\n3\nend\n");
    assert!(err.contains("LIVE 0"), "{err}");
    // `node p.js` waits for the program (no host functions given: the run reports the missing import)
    let o = Command::new("node").arg(d.path.join("out_p/p.js")).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("imports `fetchText`"), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_rejection_that_is_not_a_mountain_error_ends_the_program_with_101() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7rej");
    build(&d.path, "rej", "#target(wasm) { import \"js\" async fn boom(v: i32) -> i32; }\nasync fn main() { println(\"start\"); let x = await boom(1); println(x); }\n", false);
    let (out, err, code) = node(&d.path, "import { instantiate } from \"./out_rej/rej.js\";\nconst m = await instantiate({ js: { boom: async () => { throw new Error(\"nope\"); } } });\nprocess.exit(await m.run());\n");
    assert_eq!(code, 101, "{err}");
    assert_eq!(out, "start\n");
    assert!(err.contains("thread 'main' panicked: uncaught JavaScript rejection: Error: nope"), "{err}");
}

#[test]
fn a_synchronous_wait_for_a_host_promise_is_the_documented_panic_and_a_real_deadlock_stays_one() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7wait");
    build(&d.path, "sync", "#target(wasm) { import \"js\" async fn slow(v: i32) -> i32; }\nasync fn work() -> i32 { return await slow(1); }\nfn main() { let h = spawn work(); println(\"waiting\"); println(h.join()); }\n", false);
    let (out, err, code) = node(&d.path, "import { instantiate } from \"./out_sync/sync.js\";\nconst m = await instantiate({ js: { slow: async (v) => v } });\nprocess.exit(await m.run());\n");
    assert_eq!((out.as_str(), code), ("waiting\n", 101), "{err}");
    assert!(err.contains("thread 'main' panicked: a synchronous wait cannot finish while it waits for a JavaScript promise; use `await`"), "{err}");
    build(
        &d.path,
        "dead",
        "#target(wasm) { import \"js\" async fn slow(v: i32) -> i32; }\nasync fn waiter(rx: Receiver<i32>) -> i32 { match await rx.recv() { Some(v) => v, None => 0 } }\nasync fn main() { let (tx, rx) = channel::<i32>(1); let h = spawn waiter(rx); println(\"x\"); println(await h); drop(tx); let _ = await slow(1); }\n",
        false,
    );
    let (out, err, code) = node(&d.path, "import { instantiate } from \"./out_dead/dead.js\";\nconst m = await instantiate({ js: { slow: async (v) => v } });\nprocess.exit(await m.run());\n");
    assert_eq!((out.as_str(), code), ("x\n", 101), "{err}");
    assert!(err.contains("thread 'main' panicked: deadlock: no task can make progress"), "{err}");
}

#[test]
fn an_exported_async_fn_called_1000_times_at_once_and_a_panic_in_one() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7many");
    let src = r#"#target(wasm) { import "js" async fn fetchNum(x: i32) -> i32; }
export async fn double(x: i32) -> i32 { let v = await fetchNum(x); return v * 2; }
export async fn greet(name: String) -> String { await sleepMs(20); return name; }
export async fn risky(x: i32) -> Result<i32, String> { if x < 0 { return Err(String::from("negative")); } return Ok(x); }
export async fn boom(x: i32) -> i32 { if x > 0 { panic("bad"); } return x; }
"#;
    build(&d.path, "lib", src, false);
    let (out, err, code) = node(
        &d.path,
        r#"import { instantiate, MountainError } from "./out_lib/lib.js";
const m = await instantiate({ js: { fetchNum: (x) => new Promise((r) => setTimeout(() => r(x + 1), 5)) } });
const rs = await Promise.all(Array.from({ length: 1000 }, (_, k) => m.double(k)));
console.log(rs[0], rs[999], rs.length, rs.every((v, k) => v === (k + 1) * 2));
console.log(await m.greet("hi"), await m.risky(4));
try { await m.risky(-1); } catch (e) { console.log(e instanceof MountainError, e.error); }
console.log(m.liveBytes());
try { await m.boom(1); } catch (e) { console.log(e.constructor.name, e.code); }
"#,
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "2 2000 1000 true\nhi 4\ntrue negative\n0\nMountainPanic 101\n");
}

/// the export list guard of §9.6: `__mtn_resolve`/`__mtn_reject` only in a module that uses `async` across the boundary
#[test]
fn the_async_exports_exist_only_in_a_module_that_uses_async_across_the_boundary() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7exp");
    build(&d.path, "plain", "async fn main() { await sleepMs(1); println(\"p\"); }\n", false);
    build(&d.path, "withimp", "#target(wasm) { import \"js\" async fn f(v: i32) -> i32; }\nasync fn main() { println(await f(1)); }\n", false);
    build(&d.path, "withexp", "export async fn f(v: i32) -> i32 { return v; }\n", false);
    let (out, err, code) = node(
        &d.path,
        r#"import fs from "node:fs";
for (const n of ["plain", "withimp", "withexp"]) {
  const mod = new WebAssembly.Module(fs.readFileSync(new URL(`./out_${n}/${n}.wasm`, import.meta.url)));
  const ex = WebAssembly.Module.exports(mod).map((e) => e.name).filter((x) => x !== "memory").sort();
  const im = WebAssembly.Module.imports(mod).map((e) => e.name).sort();
  console.log(n, ex.join(","), "|", im.join(","));
}
"#,
    );
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "plain __mtn_alloc,__mtn_dealloc,__mtn_live_bytes,__stack_pointer,_start | exit,fmtF64,nowMs,write", "{out}");
    assert_eq!(lines[1], "withimp __mtn_alloc,__mtn_dealloc,__mtn_live_bytes,__mtn_reject,__mtn_resolve,__stack_pointer,_start | __js_finish_f,__js_start_f,armTimer,exit,fmtF64,nowMs,settle,write", "{out}");
    assert_eq!(lines[2], "withexp __mtn_alloc,__mtn_dealloc,__mtn_live_bytes,__mtn_reject,__mtn_resolve,__stack_pointer,f | armTimer,exit,nowMs,settle,write", "{out}");
}

#[test]
fn a_synchronous_main_returns_while_tasks_wait_for_a_promise_and_run_waits_for_them() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7sm");
    build(&d.path, "sm", "#target(wasm) { import \"js\" async fn slow(v: i32) -> i32; }\nasync fn work() { let v = await slow(2); println(v); }\nfn main() { let h = spawn work(); drop(h); println(\"main done\"); }\n", false);
    let (out, err, code) = node(&d.path, "import { instantiate } from \"./out_sm/sm.js\";\nconst m = await instantiate({ js: { slow: (v) => new Promise((r) => setTimeout(() => r(v), 20)) } });\nconst c = await m.run();\nconsole.log(\"code\", c, m.liveBytes());\n");
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "main done\n2\ncode 0 0\n");
}

#[test]
fn compile_errors_of_the_async_boundary() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m7err");
    let e = build_err(&d.path, "ag", "async fn g() -> Generator<i32> { yield 1; }\nfn main() {}\n");
    assert!(e.contains("`async` generators are not supported"), "{e}");
    let e = build_err(&d.path, "ab", "#target(wasm) { import \"js\" async fn f(a: borrow String) -> i32; }\nfn main() {}\n");
    assert!(e.contains("parameter `a` of `f`"), "{e}");
    assert!(!e.contains("__js_start"), "{e}");
}
