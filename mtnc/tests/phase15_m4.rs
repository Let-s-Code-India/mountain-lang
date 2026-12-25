//! Phase 15 M4: `import "js" fn` for the plain boundary types (Document 21 §9.5a, §9.12 item 10): numbers, `bool`,
//! `char`, `i64`/`u64` as `bigint`, `String`, numeric arrays, `()`; namespaces (`js`, `js:NAME`), a JS exception inside
//! an import (a panic), a JS import that calls back into an export (re-entrancy), results of the wrong kind.
//! Every Node test checks `liveBytes() == 0` after each call. Skips visibly without `clang`/`wasm-ld`/`node`
//! unless `MTN_REQUIRE_WASM=1`.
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

fn build(src: &Path, dir: &Path, release: bool) -> Result<PathBuf, String> {
    let out = dir.join("out");
    let mut c = mtnc();
    c.arg("build").arg(src).args(["--target", "wasm", "-o"]).arg(&out);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    if !o.status.success() {
        return Err(format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)));
    }
    Ok(out.join(format!("{}.js", src.file_stem().unwrap().to_string_lossy())))
}

fn node(script: &Path, glue: &Path) -> (String, String, bool) {
    let o = Command::new("node").arg(script).arg(glue).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string(), o.status.success())
}

const NUMERIC: &[&str] = &["i8", "u8", "i16", "u16", "i32", "u32", "i64", "u64", "isize", "usize", "f32", "f64"];

fn program() -> String {
    let mut imports = String::new();
    let mut fns = String::new();
    for t in NUMERIC {
        imports.push_str(&format!("    import \"js\" fn jid_{t}(x: {t}) -> {t};\n    import \"js\" fn jarr_{t}(a: [{t}]) -> [{t}];\n    import \"js\" fn jfix_{t}(a: [{t}; 4]) -> [{t}; 4];\n"));
        fns.push_str(&format!("export fn id_{t}(x: {t}) -> {t} {{ return jid_{t}(x); }}\nexport fn arr_{t}(a: [{t}]) -> [{t}] {{ return jarr_{t}(a); }}\nexport fn fix_{t}(a: [{t}; 4]) -> [{t}; 4] {{ return jfix_{t}(a); }}\n"));
    }
    format!(
        r#"#target(wasm) {{
{imports}    import "js" fn jid_bool(b: bool) -> bool;
    import "js" fn jid_char(c: char) -> char;
    import "js" fn jecho(s: String) -> String;
    import "js" fn jnothing();
    import "js" fn jgreet(s: String);
    import "js" fn jmany(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: i64, h: u64, i: f32, j: f64, k: bool, l: char, m: String, n: [i32]) -> String;
    import "js" fn jfixed0(a: [i32; 0]) -> [i32; 0];
    import "js" fn jfixedbig(a: [u64; 300]) -> [u64; 300];
    import "js:console" fn log(message: String);
    import "js:Math" fn hypot(a: f64, b: f64) -> f64;
    import "js:Math" fn sqrt(x: f64) -> f64;
    import "js:tools" fn twice(x: i32) -> i32;
}}
{fns}export fn id_bool(b: bool) -> bool {{ return jid_bool(b); }}
export fn id_char(c: char) -> char {{ return jid_char(c); }}
export fn echo(s: String) -> String {{ return jecho(s); }}
export fn nothing() {{ jnothing(); }}
export fn greet(s: String) {{ jgreet(s); }}
export fn many(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: i64, h: u64, i: f32, j: f64, k: bool, l: char, m: String, n: [i32]) -> String {{ return jmany(a, b, c, d, e, f, g, h, i, j, k, l, m, n); }}
export fn fixed0(a: [i32; 0]) -> [i32; 0] {{ return jfixed0(a); }}
export fn fixedbig(a: [u64; 300]) -> [u64; 300] {{ return jfixedbig(a); }}
export fn say(s: String) {{ log(s); }}
export fn dist(a: f64, b: f64) -> f64 {{ return hypot(a, b); }}
export fn root(x: f64) -> f64 {{ return sqrt(x); }}
export fn twiceIt(x: i32) -> i32 {{ return twice(x) + 1; }}
export fn add(a: i32, b: i32) -> i32 {{ return a + b; }}
export fn pick(a: [i32], k: usize) -> i32 {{ return a[k]; }}
fn main() {{ println("main ran"); }}
"#
    )
}

const HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const { instantiate } = await import(pathToFileURL(process.argv[2]).href);
let i = null;
let calls = 0, jscalls = 0;
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const live0 = (label) => { calls++; const l = i.liveBytes(); if (l !== 0) fail(`${label}: liveBytes() == ${l} after the call`); };
const eq = (a, b, label) => { if (!Object.is(a, b)) fail(`${label}: got ${String(a)} (${typeof a}), expected ${String(b)}`); };
const same = (a, b, label) => { if (a.length !== b.length || a.constructor !== b.constructor) fail(`${label}: ${a.constructor.name}(${a.length}) vs ${b.constructor.name}(${b.length})`); for (let k = 0; k < a.length; k++) if (!Object.is(a[k], b[k])) fail(`${label}: element ${k}: ${a[k]} vs ${b[k]}`); };
const call = (name, ...args) => { const r = i[name](...args); live0(name); return r; };

// what the imported JS functions check about what Mountain hands them
const KIND = { i8: [-128, 127], u8: [0, 255], i16: [-32768, 32767], u16: [0, 65535], i32: [-2147483648, 2147483647], u32: [0, 4294967295], isize: [-2147483648, 2147483647], usize: [0, 4294967295] };
const CLS = { i8: Int8Array, u8: Uint8Array, i16: Int16Array, u16: Uint16Array, i32: Int32Array, u32: Uint32Array, isize: Int32Array, usize: Uint32Array, f32: Float32Array, f64: Float64Array, i64: BigInt64Array, u64: BigUint64Array };
const js = {};
for (const t of Object.keys(CLS)) {
  js['jid_' + t] = (x) => {
    jscalls++;
    if (t === 'i64') { if (typeof x !== 'bigint' || x < -(2n ** 63n) || x > 2n ** 63n - 1n) fail('jid_i64 got ' + String(x)); }
    else if (t === 'u64') { if (typeof x !== 'bigint' || x < 0n || x > 2n ** 64n - 1n) fail('jid_u64 got ' + String(x) + ' ' + typeof x); }
    else if (t === 'f32' || t === 'f64') { if (typeof x !== 'number') fail('jid_' + t + ' got ' + typeof x); }
    else if (typeof x !== 'number' || !Number.isInteger(x) || x < KIND[t][0] || x > KIND[t][1]) fail(`jid_${t} got ${String(x)}`);
    return x;
  };
  js['jarr_' + t] = (a) => { jscalls++; if (!(a instanceof CLS[t])) fail('jarr_' + t + ' got ' + (a && a.constructor.name)); if (a.buffer === i.memory.buffer) fail('jarr_' + t + ': a view of linear memory, not a copy'); return a; };
  js['jfix_' + t] = (a) => { jscalls++; if (!(a instanceof CLS[t]) || a.length !== 4) fail('jfix_' + t); return a; };
}
js.jid_bool = (b) => { if (typeof b !== 'boolean') fail('bool got ' + typeof b); return b; };
js.jid_char = (c) => { if (typeof c !== 'number') fail('char got ' + typeof c); return c; };
js.jecho = (s) => { if (typeof s !== 'string') fail('string got ' + typeof s); return s; };
js.jnothing = () => { jscalls++; return 'ignored'; };
let greeted = null;
js.jgreet = (s) => { greeted = s; };
js.jmany = (a, b, c, d, e, f, g, h, ii, j, k, l, m, n) => {
  const want = [-1, 255, -300, 60000, -5, 4000000000, -(2n ** 62n), 2n ** 63n, 1.5, 2.5, true, 0x1f600, 'm'];
  const got = [a, b, c, d, e, f, g, h, ii, j, k, l, m];
  for (let q = 0; q < want.length; q++) if (!Object.is(got[q], want[q])) fail(`jmany arg ${q}: ${String(got[q])} vs ${String(want[q])}`);
  if (!(n instanceof Int32Array) || n.join() !== '1,2,3') fail('jmany array');
  return m + '!';
};
js.jfixed0 = (a) => { if (a.length !== 0) fail('fixed0'); return a; };
js.jfixedbig = (a) => { if (a.length !== 300) fail('fixedbig'); return a; };
const logged = [];
const tools = { factor: 2, twice(x) { return x * this.factor; } };   // `this` must be `imports.tools`
let first = true;
const imports = { js, tools, console: { log(s) { logged.push(s); } } };
i = await instantiate(imports);
live0('fresh instance');

for (const [t, [lo, hi]] of Object.entries(KIND)) for (const v of [lo, hi, 0 < lo ? lo : 0]) eq(call('id_' + t, v), v, `id_${t}(${v})`);
for (const v of [-(2n ** 63n), 2n ** 63n - 1n, 0n, -1n]) eq(call('id_i64', v), v, `id_i64(${v})`);
for (const v of [0n, 2n ** 64n - 1n, 1n, 2n ** 63n]) eq(call('id_u64', v), v, `id_u64(${v})`);
for (const t of ['f32', 'f64']) {
  const f = t === 'f32' ? Math.fround : (x) => x;
  for (const v of [0, 1.5, -2.25, f(0.1), Infinity, -Infinity, f(1e30)]) eq(call('id_' + t, v), f(v), `id_${t}(${v})`);
  if (!Number.isNaN(call('id_' + t, NaN))) fail(t + ' NaN');
  eq(call('id_' + t, -0), -0, `id_${t}(-0)`);
}
eq(call('id_bool', true), true, 'bool'); eq(call('id_bool', false), false, 'bool');
for (const c of [0, 0x41, 0x7ff, 0x800, 0xffff, 0x10000, 0x1f600, 0x10ffff]) eq(call('id_char', c), c, `char ${c.toString(16)}`);
eq(call('nothing'), undefined, 'unit');
// strings
for (const s of ['', 'a', 'héllo', '日本語', '🌍', '👨‍👩‍👧‍👦', '🇮🇳', '\ufeffBOM first', 'nul\0inside', 'e\u0301']) eq(call('echo', s), s, 'echo ' + JSON.stringify(s));
eq(call('echo', '\ud800'), '\ufffd', 'a lone surrogate coming back from JS is U+FFFD');
const mb = 'x'.repeat(1_000_000);
eq(call('echo', mb) === mb, true, '1 MB ascii');
const mb3 = '🌍'.repeat(250_000);
eq(call('echo', mb3) === mb3, true, '1 MB four-byte');
call('greet', 'héllo 🌍'); eq(greeted, 'héllo 🌍', 'greet');
eq(call('many', -1, 255, -300, 60000, -5, 4000000000, -(2n ** 62n), 2n ** 63n, 1.5, 2.5, true, 0x1f600, 'm', [1, 2, 3]), 'm!', 'many');
// arrays
for (const [t, Cls] of Object.entries(CLS)) {
  const big = t === 'i64' || t === 'u64';
  const mk = (n) => { const a = new Cls(n); for (let k = 0; k < n; k++) a[k] = big ? BigInt(k * 7 + 1) : (t.startsWith('f') ? k * 1.5 : (k * 3 + 1) % 100); return a; };
  for (const n of [0, 1, 3, 100, 4097]) { const a = mk(n); const r = call('arr_' + t, a); same(r, a, `arr_${t} n=${n}`); }
  same(call('fix_' + t, mk(4)), mk(4), `fix_${t}`);
}
same(call('fixed0', []), new Int32Array(0), 'fixed0');
{ const a = new BigUint64Array(300); for (let k = 0; k < 300; k++) a[k] = BigInt(k) * 0x1000000000001n; same(call('fixedbig', a), a, 'a 2400-byte fixed array (big aggregate ABI)'); }
{ const a = new Float64Array(524288); for (let k = 0; k < a.length; k++) a[k] = k * 0.5; same(call('arr_f64', a), a, '4 MB f64'); }
{ const a = new Int32Array(1048576); for (let k = 0; k < a.length; k++) a[k] = k - 500000; same(call('arr_i32', a), a, '4 MB i32'); }
// namespaces
call('say', 'to the console'); eq(logged.join('|'), 'to the console', 'imports.console.log');
eq(call('dist', 3, 4), 5, 'globalThis.Math.hypot');
eq(call('root', 2), Math.SQRT2, 'globalThis.Math.sqrt');
eq(call('twiceIt', 20), 41, '`this` of imports.tools');
// a long loop: no leak, memory does not keep growing
const m0 = i.memory.buffer.byteLength;
for (let k = 0; k < 3000; k++) { const s = 'loop ' + k + ' ' + 'é'.repeat(k % 50); if (i.echo(s) !== s) fail('loop'); if (k % 500 === 0) live0('loop'); }
live0('after the loop');
if (i.memory.buffer.byteLength > m0 + 2 * 65536) fail('memory kept growing');

// ---- a result of the wrong kind is a panic that names the import and the problem; the instance is unusable afterwards
async function bad(name, make, call_, re) {
  const inst = await instantiate({ js: { ...js, [name]: make }, tools, console: { log() {} } });
  let e = null;
  try { call_(inst); } catch (x) { e = x; }
  if (!e || e.name !== 'MountainPanic' || e.code !== 101) fail(`${name}: ${e && e.name}: ${e && e.message}`);
  if (!re.test(e.message)) fail(`${name}: message ${e.message} does not match ${re}`);
  let e2 = null;
  try { inst.add(1, 2); } catch (x) { e2 = x; }
  if (!e2 || !/unusable after a panic or trap/.test(e2.message)) fail(`${name}: instance still usable`);
}
await bad('jid_u8', () => 300, (m) => m.id_u8(1), /uncaught JavaScript exception: RangeError: import js\.jid_u8: the result must be between 0 and 255, got 300/);
await bad('jid_i32', () => 1.5, (m) => m.id_i32(1), /TypeError: import js\.jid_i32: the result must be an integer number/);
await bad('jid_i32', () => undefined, (m) => m.id_i32(1), /TypeError: import js\.jid_i32: the result must be an integer number, got undefined/);
await bad('jid_i64', () => 5, (m) => m.id_i64(1n), /TypeError: import js\.jid_i64: the result must be a bigint/);
await bad('jid_bool', () => 1, (m) => m.id_bool(true), /TypeError: import js\.jid_bool: the result must be a boolean/);
await bad('jecho', () => 7, (m) => m.echo('x'), /TypeError: import js\.jecho: the result must be a string, got number/);
await bad('jarr_i32', () => new Float64Array(2), (m) => m.arr_i32([1]), /TypeError: import js\.jarr_i32: the result must be a Int32Array or an Array/);
await bad('jfix_i32', () => [1, 2, 3], (m) => m.fix_i32([1, 2, 3, 4]), /RangeError: import js\.jfix_i32: the result must have exactly 4 elements, got 3/);
await bad('jid_char', () => 0xd800, (m) => m.id_char(65), /RangeError: import js\.jid_char: the result must be a Unicode scalar value/);

// ---- a JS exception inside an import: a panic with the text `uncaught JavaScript exception: ...`
await bad('jecho', () => { throw new Error('boom'); }, (m) => m.echo('x'), /^thread 'main' panicked: uncaught JavaScript exception: Error: boom$/);
await bad('jecho', () => { throw 'a plain string'; }, (m) => m.echo('x'), /uncaught JavaScript exception: a plain string$/);
await bad('jecho', () => { throw { toString() { return 'an object'; } }; }, (m) => m.echo('x'), /uncaught JavaScript exception: an object$/);
await bad('jecho', () => { throw null; }, (m) => m.echo('x'), /uncaught JavaScript exception: null$/);
// the panic text goes to stderr as on native
{
  let seen = '';
  const inst = await instantiate({ stderr: (t) => { seen += t; }, js: { ...js, jecho: () => { throw new RangeError('deep'); } }, tools, console: { log() {} } });
  try { inst.echo('x'); fail('no throw'); } catch (_) {}
  if (!seen.includes("thread 'main' panicked: uncaught JavaScript exception: RangeError: deep")) fail('stderr: ' + seen);
}

// ---- re-entrancy: an imported function may call exports (of the same instance), also deeply; it may catch their errors
{
  let inst = null;
  let depth = 0;
  const jsr = { ...js };
  jsr.jid_i32 = (x) => { if (x <= 0) return 0; depth++; return inst.id_i32(x - 1) + 1; };   // export -> import -> export -> ...
  inst = await instantiate({ js: jsr, tools, console: { log() {} } });
  eq(inst.id_i32(200), 200, 're-entrant depth 200'); eq(depth, 200, 'depth');
  eq(inst.liveBytes(), 0, 'liveBytes after the re-entrant calls');
  // an import that calls an export with arguments it must pass through the glue (strings and arrays both ways)
  const inst2 = await instantiate({ js: { ...js, jecho: (s) => (s.length > 3 ? inst2.echo(s.slice(1)) + '.' : s) }, tools, console: { log() {} } });
  eq(inst2.echo('abcdef'), 'def...', 're-entrant echo (3 levels deep, strings both ways)');
  eq(inst2.liveBytes(), 0, 'liveBytes after re-entrant strings');
  // an import that calls an export with a bad argument and catches the glue's TypeError: the instance stays usable
  let caught = null;
  const inst3 = await instantiate({ js: { ...js, jid_i32: (x) => { try { inst3.id_u8(300); } catch (e) { caught = e; } return x; } }, tools, console: { log() {} } });
  eq(inst3.id_i32(5), 5, 'import that catches a bad-argument error'); eq(caught instanceof RangeError, true, 'RangeError caught inside the import');
  eq(inst3.liveBytes(), 0, 'liveBytes'); eq(inst3.add(1, 2), 3, 'usable');
  // an import that calls something that is no export: a plain JS TypeError it can catch
  let inner = null;
  const inst4 = await instantiate({ js: { ...js, jecho: (s) => { try { inst4.nope(); } catch (e) { inner = e; } return s; } }, tools, console: { log() {} } });
  eq(inst4.echo('z'), 'z', 'import calling something that does not exist'); eq(inner instanceof TypeError, true, 'plain JS TypeError');
  // run() cannot be started from inside an import
  let runP = null;
  const inst5 = await instantiate({ js: { ...js, jid_i32: (x) => { runP = inst5.run(); return x; } }, tools, console: { log() {} } });
  eq(inst5.id_i32(1), 1, 'import that tries run()');
  let runErr = null; try { await runP; } catch (e) { runErr = e; }
  if (!runErr || !/run\(\) cannot be called while/.test(runErr.message)) fail('run() from an import: ' + (runErr && runErr.message));
  // an import that triggers a panic in an export and swallows the exception: the outer call returns, then the instance is unusable
  let swallowed = null;
  const inst6 = await instantiate({ js: { ...js, jid_i32: (x) => { try { inst6.arr_u8([1, 2, 3, 999]); } catch (e) { swallowed = e; } return x; } }, tools, console: { log() {} } });
  eq(inst6.id_i32(9), 9, 'outer call returns');
  eq(swallowed instanceof RangeError, true, 'the glue rejected the bad element before entering wasm: no panic, nothing poisoned');
  eq(inst6.add(1, 1), 2, 'usable');
  // a REAL panic of an export called from an import, swallowed by the import: the outer call goes on and returns,
  // but the instance is unusable afterwards (the frames of the panicking call never finished)
  let panicked = null;
  const inst7 = await instantiate({ js: { ...js, jid_i32: (x) => { try { inst7.pick([1], 5); } catch (e) { panicked = e; } return x; } }, tools, console: { log() {} } });
  eq(inst7.id_i32(4), 4, 'outer call of a swallowed inner panic returns');
  eq(panicked !== null && panicked.name === 'MountainPanic' && panicked.code === 101, true, 'the inner call threw MountainPanic');
  let after = null; try { inst7.add(1, 1); } catch (e) { after = e; }
  if (!after || !/unusable after a panic or trap/.test(after.message)) fail('instance after a swallowed inner panic');
}
// a missing import makes instantiate() fail with a message that names it
for (const [bag, name] of [[{ js: { ...js, jecho: undefined } }, 'jecho'], [{ js, console: {} , tools: { } }, 'twice'], [{ js: { ...js }, console: undefined, tools }, 'log']]) {
  let e = null;
  try { await instantiate(bag); } catch (x) { e = x; }
  if (name === 'log') { if (e) fail('console.log is found on globalThis.console: ' + e.message); continue; }
  if (!e || !e.message.includes('`' + name + '`')) fail(`missing ${name}: ` + (e && e.message));
}
// `run()` and the main program
{
  let out = '';
  const inst = await instantiate({ stdout: (t) => { out += t; }, js, tools, console: { log() {} } });
  eq(await inst.run(), 0, 'run'); eq(out, 'main ran\n', 'main output'); eq(inst.liveBytes(), 0, 'liveBytes after run');
  eq(inst.id_i32(3), 3, 'exports work after run()');
}
console.log(`ALL OK (${calls} exported calls, ${jscalls} imported calls checked)`);
"#;

fn run_all(release: bool) {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new(if release { "p15m4all_rel" } else { "p15m4all_dbg" });
    let f = d.path.join("imp.mtn");
    fs::write(&f, program()).unwrap();
    let glue = build(&f, &d.path, release).unwrap_or_else(|e| panic!("build failed: {e}"));
    let h = d.path.join("h.mjs");
    fs::write(&h, HARNESS).unwrap();
    let (out, err, ok) = node(&h, &glue);
    assert!(ok && out.contains("ALL OK"), "stdout:\n{out}\nstderr:\n{err}");
}

#[test]
fn imports_of_every_plain_type_round_trip_and_free_everything_debug() {
    run_all(false);
}

#[test]
fn imports_of_every_plain_type_round_trip_and_free_everything_release() {
    run_all(true);
}

// ------------------------------------------------------------------------------------------------ a program that runs main

const MAIN_PROGRAM: &str = r#"
#target(wasm) {
    import "js:console" fn log(message: String);
    import "js" fn square(x: f64) -> f64;
    import "js" fn boom(why: String);
}
fn show(x: f64) {
    #target(wasm) { log("wasm says hello"); }
    #target(native) { println("native says hello"); }
    #target(wasm) { println(square(x)); }
    #target(native) { println(x * x); }
}
fn main() {
    show(3.0);
    #target(wasm) { boom("from main"); println("not reached"); }
}
"#;

#[test]
fn an_exception_in_an_import_called_from_main_ends_the_program_with_101() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m4main");
    let f = d.path.join("prog.mtn");
    fs::write(&f, MAIN_PROGRAM).unwrap();
    let glue = build(&f, &d.path, false).unwrap_or_else(|e| panic!("build failed: {e}"));
    let h = d.path.join("h.mjs");
    fs::write(
        &h,
        r#"
import { pathToFileURL } from 'node:url';
const { instantiate } = await import(pathToFileURL(process.argv[2]).href);
const logged = [];
const m = await instantiate({ js: { square: (x) => x * x, boom: (w) => { throw new Error('boom ' + w); } }, console: { log: (s) => logged.push(s) } });
const code = await m.run();
console.log('CODE ' + code + ' LOGGED ' + logged.join('|'));
console.log('OK');
"#,
    )
    .unwrap();
    let (out, err, ok) = node(&h, &glue);
    assert!(ok && out.contains("CODE 101 LOGGED wasm says hello") && out.contains("OK"), "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("9\n"), "square(3) must have been printed by main: {out}");
    assert!(err.contains("thread 'main' panicked: uncaught JavaScript exception: Error: boom from main"), "stderr:\n{err}");
    // the same source builds and runs natively with the native branches
    let o = mtnc().arg("run").arg(&f).output().unwrap();
    let so = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && so.trim_end() == "native says hello\n9", "native run: {so}{}", String::from_utf8_lossy(&o.stderr));
}

// ------------------------------------------------------------------------------------------------ errors at build time

fn build_err(src: &str, dir: &Path, name: &str) -> String {
    let f = dir.join(format!("{name}.mtn"));
    fs::write(&f, src).unwrap();
    match build(&f, &dir.join(name), false) {
        Ok(_) => panic!("`{src}` should not build"),
        Err(e) => e,
    }
}

#[test]
fn imports_that_this_milestone_cannot_do_say_which_milestone_does() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m4err");
    let wrap = |decl: &str, call: &str| format!("#target(wasm) {{ {decl} }}\nfn main() {{ #target(wasm) {{ {call} }} }}\n");
    let e = build_err(&wrap("import \"js\" fn f(a: Option<i32>);", "f(None);"), &d.path, "a");
    assert!(e.contains("`import \"js\" fn f`: parameter `a` has the type `Option<i32>`") && e.contains("milestone M5 of Phase 15"), "{e}");
    let e = build_err(&wrap("import \"js\" fn f() -> (i32, i32);", "let t = f();"), &d.path, "b");
    assert!(e.contains("the return type") && e.contains("milestone M5"), "{e}");
    let e = build_err(&wrap("import \"js\" async fn f(a: i32) -> i32;", "let t = 1;"), &d.path, "c");
    assert!(e.contains("`import \"js\" async fn f`") && e.contains("milestone M7"), "{e}");
    let e = build_err(&wrap("import \"js:stdout\" fn f(a: i32);", "f(1);"), &d.path, "d");
    assert!(e.contains("the namespace `stdout` is reserved"), "{e}");
    let e = build_err(&wrap("import \"js\" fn f(a: [bool]);", "let t = 1;"), &d.path, "e");
    assert!(e.contains("arrays of anything but numbers") && e.contains("milestone M5"), "{e}");
    // the same host function declared twice with different types
    let e = build_err("#target(wasm) { import \"js\" fn f(a: i32); mod m { #target(wasm) { import \"js\" fn f(a: f64); } } }\nfn main() { }\n", &d.path, "f");
    assert!(e.contains("declared twice with different types") || e.contains("`f`"), "{e}");
    // outside `#target(wasm)`: the exact text of §9.5a
    let e = build_err("import \"js\" fn f();\nfn main() {}\n", &d.path, "g");
    assert!(e.contains("`import \"js\"` only exists for the wasm target: put it inside a `#target(wasm)` block"), "{e}");
}

// ------------------------------------------------------------------------------------------------ .d.ts

#[test]
fn the_declaration_file_describes_the_imports_object() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m4dts");
    let f = d.path.join("api.mtn");
    fs::write(&f, program()).unwrap();
    let glue = build(&f, &d.path, false).unwrap();
    let out = glue.parent().unwrap();
    let dts = fs::read_to_string(out.join("api.d.ts")).unwrap();
    for line in [
        "  js?: {",
        "    jid_i64?: (x: bigint) => bigint;",
        "    jecho?: (s: string) => string;",
        "    jarr_f64?: (a: Float64Array) => Float64Array | number[];",
        "    jid_bool?: (b: boolean) => boolean;",
        "    jnothing?: () => void;",
        "  console?: {",
        "    log?: (message: string) => void;",
        "  Math?: {",
        "    hypot?: (a: number, b: number) => number;",
        "  tools?: {",
        "    twice?: (x: number) => number;",
    ] {
        assert!(dts.contains(line), "api.d.ts lacks `{line}`:\n{dts}");
    }
    let Some(tsc) = ["tsc"].iter().find(|c| have(c)) else {
        eprintln!("note: `tsc` not found; only the structural checks ran");
        return;
    };
    fs::write(
        out.join("client.ts"),
        r#"import { instantiate } from "./api.js";
const m = await instantiate({
  js: { jid_i64: (x: bigint) => x, jecho: (s: string) => s.toUpperCase(), jarr_f64: (a: Float64Array) => a, jnothing: () => {} },
  console: { log: (s: string) => { void s; } },
  Math: { hypot: (a: number, b: number) => a + b },
  tools: { twice: (x: number) => x * 2 },
});
const n: number = m.dist(3, 4);
void n;
"#,
    )
    .unwrap();
    fs::write(out.join("bad.ts"), "import { instantiate } from \"./api.js\";\nawait instantiate({ js: { jecho: (s: number) => 'x' }, tools: { twice: (x: number) => 'no' } });\n").unwrap();
    let run = |file: &str| Command::new(tsc).current_dir(out).args(["--noEmit", "--strict", "--target", "es2022", "--module", "es2022", "--moduleResolution", "bundler", "--lib", "es2022,dom", file]).output().unwrap();
    let ok = run("client.ts");
    assert!(ok.status.success(), "tsc rejected a correct client:\n{}{}", String::from_utf8_lossy(&ok.stdout), String::from_utf8_lossy(&ok.stderr));
    let bad = run("bad.ts");
    let text = String::from_utf8_lossy(&bad.stdout).to_string();
    assert!(!bad.status.success() && text.matches("error TS").count() >= 2, "tsc should reject the wrong imports object:\n{text}");
}
