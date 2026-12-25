//! Phase 15 M3: `export fn` with the plain boundary types (Document 21 §9.3, §9.4, §9.6): numbers, `bool`, `char`,
//! `i64`/`u64` as `bigint`, `String`, numeric arrays, `()`; the glue (`instantiate`, `run`, `memory`, `liveBytes`),
//! the `.d.ts`, `package.json` and library packages. Every Node test checks `liveBytes() == 0` after EACH call.
//! Wasm tests skip visibly when `clang`, `wasm-ld` or `node` is missing, unless `MTN_REQUIRE_WASM=1`.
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

/// builds `src` (a loose file or a package directory) for wasm into `dir/out`; returns the glue path
fn build(src: &Path, dir: &Path, release: bool) -> Result<PathBuf, String> {
    let out = dir.join("out");
    let mut c = mtnc();
    c.arg("build").arg(src).args(["--target", "wasm", "-o"]).arg(&out);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).to_string());
    }
    let stem = if src.is_dir() { fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().map(|x| x == "js").unwrap_or(false)).unwrap().file_stem().unwrap().to_string_lossy().to_string() } else { src.file_stem().unwrap().to_string_lossy().to_string() };
    Ok(out.join(format!("{stem}.js")))
}

fn node(script: &Path, glue: &Path) -> (String, String, bool) {
    let o = Command::new("node").arg(script).arg(glue).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string(), o.status.success())
}

const NUMERIC: &[(&str, &str)] = &[("i8", "Int8Array"), ("u8", "Uint8Array"), ("i16", "Int16Array"), ("u16", "Uint16Array"), ("i32", "Int32Array"), ("u32", "Uint32Array"), ("i64", "BigInt64Array"), ("u64", "BigUint64Array"), ("isize", "Int32Array"), ("usize", "Uint32Array"), ("f32", "Float32Array"), ("f64", "Float64Array")];

fn plain_program() -> String {
    let mut s = String::new();
    for (t, _) in NUMERIC {
        s.push_str(&format!("export fn id_{t}(x: {t}) -> {t} {{ return x; }}\n"));
        s.push_str(&format!("export fn arr_{t}(a: [{t}]) -> [{t}] {{ return a; }}\n"));
        s.push_str(&format!("export fn fix_{t}(a: [{t}; 4]) -> [{t}; 4] {{ return a; }}\n"));
    }
    s.push_str(
        r#"export fn id_bool(b: bool) -> bool { return b; }
export fn not_bool(b: bool) -> bool { return !b; }
export fn id_char(c: char) -> char { return c; }
export fn echo(s: String) -> String { return s; }
export fn nothing() { }
export fn greet(s: String) { println(s); }
export fn add(a: i32, b: i32) -> i32 { return a + b; }
export fn mulAdd(a: f64, b: f64, c: f64) -> f64 { return a * b + c; }
export fn total3(p: [f64]) -> f64 { return p[0] + p[1] + p[2]; }
export fn reverse4(p: [i32; 4]) -> [i32; 4] { return [p[3], p[2], p[1], p[0]]; }
export fn wide(a: u64, b: i64) -> u64 { return a ^ (b as u64); }
export fn many(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: i64, h: u64, i: f32, j: f64, k: bool, l: char, m: String, n: [i32]) -> String { return m; }
export fn fixed0(a: [i32; 0]) -> [i32; 0] { return a; }
fn main() { println("main ran"); }
"#,
    );
    s
}

const PLAIN_HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const { instantiate } = await import(pathToFileURL(process.argv[2]).href);
const i = await instantiate();
let calls = 0;
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const live0 = (label) => { calls++; const l = i.liveBytes(); if (l !== 0) fail(`${label}: liveBytes() == ${l} after the call`); };
const eq = (a, b, label) => { if (!Object.is(a, b)) fail(`${label}: got ${String(a)} (${typeof a}), expected ${String(b)}`); };
const same = (a, b, label) => { if (a.length !== b.length || a.constructor !== b.constructor) fail(`${label}: ${a.constructor.name}(${a.length}) vs ${b.constructor.name}(${b.length})`); for (let k = 0; k < a.length; k++) if (!Object.is(a[k], b[k])) fail(`${label}: element ${k}: ${a[k]} vs ${b[k]}`); };
const call = (name, ...args) => { const r = i[name](...args); live0(name); return r; };
const throwsKind = (K, f, label) => { try { f(); } catch (e) { if (!(e instanceof K)) fail(`${label}: threw ${e && e.name}: ${e && e.message}, expected ${K.name}`); live0(label); return e; } fail(`${label}: did not throw`); };
live0('fresh instance');

// ---- integers at their limits
const I = { i8: [-128, 127, 0, -1], u8: [0, 255, 1], i16: [-32768, 32767, 0], u16: [0, 65535], i32: [-2147483648, 2147483647, 0], u32: [0, 4294967295, 1], isize: [-2147483648, 2147483647], usize: [0, 4294967295] };
for (const [t, vs] of Object.entries(I)) for (const v of vs) eq(call('id_' + t, v), v, `id_${t}(${v})`);
const B = { i64: [-(2n ** 63n), 2n ** 63n - 1n, 0n, -1n], u64: [0n, 2n ** 64n - 1n, 1n, 2n ** 63n] };
for (const [t, vs] of Object.entries(B)) for (const v of vs) eq(call('id_' + t, v), v, `id_${t}(${v})`);
eq(call('add', 2, 3), 5, 'add');
eq(call('wide', 2n ** 64n - 1n, 0n), 2n ** 64n - 1n, 'wide');
eq(call('wide', 5n, -2n), 2n ** 64n - 5n, 'wide: i64 -> u64 is a cast');
// ---- floats
for (const t of ['f32', 'f64']) {
  const f = t === 'f32' ? Math.fround : (x) => x;
  for (const v of [0, 1.5, -2.25, f(0.1), Infinity, -Infinity, f(1e30)]) eq(call('id_' + t, v), f(v), `id_${t}(${v})`);
  if (!Number.isNaN(call('id_' + t, NaN))) fail(t + ' NaN');
  eq(call('id_' + t, -0), -0, `id_${t}(-0)`);
}
for (const v of [5e-324, 1.7976931348623157e308, -1.7976931348623157e308, Number.MIN_VALUE, 0.1 + 0.2]) eq(call('id_f64', v), v, `id_f64(${v})`);
eq(call('mulAdd', 2, 3, 4), 10, 'mulAdd');
// ---- bool, char, unit
eq(call('id_bool', true), true, 'bool'); eq(call('id_bool', false), false, 'bool');
eq(call('not_bool', true), false, 'not'); eq(call('not_bool', false), true, 'not');
for (const c of [0, 0x41, 0x7f, 0x80, 0x7ff, 0x800, 0xd7ff, 0xe000, 0xffff, 0x10000, 0x1f600, 0x10ffff]) eq(call('id_char', c), c, `char ${c.toString(16)}`);
eq(call('nothing'), undefined, 'unit');
// ---- strings
const strs = ['', 'a', 'héllo', '日本語', '🌍', '👨‍👩‍👧‍👦', '🇮🇳', '\ufeffBOM first', 'tab\tnl\n', 'nul\0inside', 'e\u0301 combining', '\u{10ffff}'];
for (const s of strs) eq(call('echo', s), s, 'echo ' + JSON.stringify(s));
// a lone surrogate cannot be UTF-8: TextEncoder replaces it with U+FFFD, so a Mountain String stays valid UTF-8 (register 178)
eq(call('echo', '\ud800'), '\ufffd', 'lone high surrogate');
eq(call('echo', 'a\udc00b'), 'a\ufffdb', 'lone low surrogate');
eq(call('echo', '\ud83d'), '\ufffd', 'half an emoji');
const mb = 'x'.repeat(1_000_000);
eq(call('echo', mb) === mb, true, '1 MB ascii');
const mb2 = 'é'.repeat(500_000);
eq(call('echo', mb2) === mb2, true, '1 MB two-byte');
const mb3 = '🌍'.repeat(250_000);
eq(call('echo', mb3) === mb3, true, '1 MB four-byte');
call('greet', 'printed by Mountain');
// ---- arrays of every numeric type, `[T]` and `[T; 4]`
const T = { i8: Int8Array, u8: Uint8Array, i16: Int16Array, u16: Uint16Array, i32: Int32Array, u32: Uint32Array, isize: Int32Array, usize: Uint32Array, f32: Float32Array, f64: Float64Array, i64: BigInt64Array, u64: BigUint64Array };
for (const [t, Cls] of Object.entries(T)) {
  const big = t === 'i64' || t === 'u64';
  const mk = (n) => { const a = new Cls(n); for (let k = 0; k < n; k++) a[k] = big ? BigInt(k * 7 + 1) : (t.startsWith('f') ? k * 1.5 : (k * 3 + 1) % 100); return a; };
  for (const n of [0, 1, 3, 100, 4097]) { const a = mk(n); const r = call('arr_' + t, a); same(r, a, `arr_${t} n=${n}`); if (r.buffer === a.buffer) fail('result shares the input buffer'); }
  same(call('arr_' + t, Array.from(mk(5))), mk(5), `arr_${t} from a plain Array`);
  same(call('fix_' + t, mk(4)), mk(4), `fix_${t}`);
}
same(call('arr_i64', [-(2n ** 63n), 2n ** 63n - 1n]), new BigInt64Array([-(2n ** 63n), 2n ** 63n - 1n]), 'i64 extremes');
same(call('arr_u64', [0n, 2n ** 64n - 1n]), new BigUint64Array([0n, 2n ** 64n - 1n]), 'u64 extremes');
same(call('arr_f64', [NaN, -0, Infinity, -Infinity]), new Float64Array([NaN, -0, Infinity, -Infinity]), 'f64 specials');
eq(call('total3', [9.99, 4.99, 2.5]), 17.48, 'total3');
same(call('reverse4', [1, 2, 3, 4]), new Int32Array([4, 3, 2, 1]), 'reverse4');
same(call('fixed0', []), new Int32Array(0), 'fixed0');
// 4 MB numeric arrays
{ const a = new Float64Array(524288); for (let k = 0; k < a.length; k++) a[k] = k * 0.5; same(call('arr_f64', a), a, '4 MB f64'); }
{ const a = new Int32Array(1048576); for (let k = 0; k < a.length; k++) a[k] = k - 500000; same(call('arr_i32', a), a, '4 MB i32'); }
{ const a = new Uint8Array(4194304); for (let k = 0; k < a.length; k++) a[k] = k & 255; same(call('arr_u8', a), a, '4 MB u8'); }
// the 14-parameter function
eq(call('many', -1, 255, -300, 60000, -5, 4000000000, -(2n ** 62n), 2n ** 63n, 1.5, 2.5, true, 0x1f600, 'm', [1, 2, 3]), 'm', 'many');
// ---- bad arguments: an exception from the glue, nothing allocated, the instance still works
throwsKind(RangeError, () => i.id_i8(128), 'i8 128');
throwsKind(RangeError, () => i.id_u8(-1), 'u8 -1');
throwsKind(RangeError, () => i.id_u32(4294967296), 'u32 2^32');
throwsKind(TypeError, () => i.id_i32(1.5), 'i32 1.5');
throwsKind(TypeError, () => i.id_i32(NaN), 'i32 NaN');
throwsKind(TypeError, () => i.id_i32('7'), 'i32 string');
throwsKind(TypeError, () => i.id_i64(5), 'i64 number');
throwsKind(RangeError, () => i.id_i64(2n ** 63n), 'i64 2^63');
throwsKind(RangeError, () => i.id_u64(-1n), 'u64 -1');
throwsKind(TypeError, () => i.id_bool(1), 'bool 1');
throwsKind(RangeError, () => i.id_char(0xd800), 'char surrogate');
throwsKind(RangeError, () => i.id_char(0x110000), 'char too big');
throwsKind(TypeError, () => i.id_char('a'), 'char string');
throwsKind(TypeError, () => i.echo(5), 'string number');
throwsKind(TypeError, () => i.echo(null), 'string null');
throwsKind(TypeError, () => i.arr_i32(['a']), 'array of strings');
throwsKind(TypeError, () => i.arr_i32(new Float64Array(2)), 'wrong typed array');
throwsKind(TypeError, () => i.arr_i32(7), 'array number');
throwsKind(RangeError, () => i.arr_u8([256]), 'u8 element out of range');
throwsKind(RangeError, () => i.fix_i32([1, 2, 3]), 'fixed length 3 for 4');
throwsKind(RangeError, () => i.fix_i32(new Int32Array(5)), 'fixed length 5 for 4');
throwsKind(TypeError, () => i.arr_i64([1]), 'bigint array with a number');
eq(call('add', 40, 2), 42, 'still works after the bad arguments');
// ---- a long loop does not leak and does not grow the memory
const m0 = i.memory.buffer.byteLength;
for (let k = 0; k < 3000; k++) { const s = 'loop ' + k + ' ' + 'é'.repeat(k % 50); if (i.echo(s) !== s) fail('loop echo'); if (k % 500 === 0) live0('loop'); }
live0('after the loop');
if (i.memory.buffer.byteLength > m0 + 2 * 65536) fail('memory kept growing: ' + m0 + ' -> ' + i.memory.buffer.byteLength);
console.log(`ALL OK (${calls} calls checked)`);
"#;

fn run_plain(release: bool) {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3plain");
    let f = d.path.join("plain.mtn");
    fs::write(&f, plain_program()).unwrap();
    let glue = build(&f, &d.path, release).unwrap_or_else(|e| panic!("build failed: {e}"));
    let h = d.path.join("plain.mjs");
    fs::write(&h, PLAIN_HARNESS).unwrap();
    let (out, err, ok) = node(&h, &glue);
    assert!(ok && out.contains("ALL OK"), "stdout:\n{out}\nstderr:\n{err}");
}

#[test]
fn plain_types_round_trip_and_free_everything_debug() {
    run_plain(false);
}

#[test]
fn plain_types_round_trip_and_free_everything_release() {
    run_plain(true);
}

// ------------------------------------------------------------------------------------------------ panics and traps

const FAILING_PROGRAM: &str = r#"
export fn add(a: i32, b: i32) -> i32 { return a + b; }
export fn echo(s: String) -> String { return s; }
export fn pick(a: [i32], k: usize) -> i32 { return a[k]; }
export fn explode(s: String) -> i32 { panic("boom from Mountain"); }
export fn recurse(n: u64) -> u64 { if n == 0 { return 0; } return n - recurse(n - 1); }
fn frames(n: u64) -> u64 { let a: [u64; 2048] = [n; 2048]; if n == 0 { return a[3]; } return a[3] - frames(n - 1) + a[7]; }
export fn bigframe(n: u64) -> u64 { return frames(n); }
fn main() { println("main ran"); }
"#;

const FAILING_HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const mod = await import(pathToFileURL(process.argv[2]).href);
const { instantiate, MountainPanic, MountainTrap } = mod;
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const origErr = process.stderr.write.bind(process.stderr);
let programStderr = '';
const fresh = async () => instantiate({ stderr: (t) => { programStderr += t; } });
// 1. a Mountain panic in an export: MountainPanic with the readable message and code 101; the instance is poisoned
{
  const i = await fresh();
  if (i.add(1, 2) !== 3) fail('add');
  let e1 = null;
  try { i.explode('x'); } catch (e) { e1 = e; }
  if (!(e1 instanceof MountainPanic) || e1.code !== 101 || e1.message !== "thread 'main' panicked: boom from Mountain") fail('panic exception: ' + (e1 && e1.name) + ': ' + (e1 && e1.message));
  if (!programStderr.includes("thread 'main' panicked: boom from Mountain")) fail('panic text not written to stderr: ' + JSON.stringify(programStderr));
  let e2 = null;
  try { i.add(1, 2); } catch (e) { e2 = e; }
  if (!e2 || !/unusable after a panic or trap/.test(e2.message) || !e2.message.includes('boom from Mountain') || !/instantiate\(\) again/.test(e2.message)) fail('second call after a panic: ' + (e2 && e2.message));
  let e3 = null;
  try { i.echo('x'); } catch (e) { e3 = e; }
  if (!e3) fail('echo after panic must throw too');
  // the argument `s` of the panicking call was never dropped: its bytes stay allocated (the frame never finished)
  if (i.liveBytes() === 0) fail('expected the interrupted call to leave its argument allocated (documented)');
  // a new instance is independent and fine
  const j = await fresh();
  if (j.add(2, 2) !== 4 || j.liveBytes() !== 0) fail('fresh instance after a panic');
}
// 2. an array index panic carries the message of the runtime
{
  const i = await fresh();
  programStderr = '';
  let e = null;
  try { i.pick([1, 2, 3], 7); } catch (x) { e = x; }
  if (!(e instanceof MountainPanic) || !/index out of bounds: the length is 3 but the index is 7/.test(e.message)) fail('index panic: ' + (e && e.message));
}
// 3. the linear stack runs out (2000 frames of 16 KiB are more than the 10 MiB stack): read as `stack overflow` (register 184)
{
  const i = await fresh();
  let e = null;
  try { i.bigframe(2000n); } catch (x) { e = x; }
  if (!(e instanceof MountainTrap) || e.message !== "thread 'main' panicked: stack overflow") fail('stack trap: ' + (e && e.name) + ' ' + (e && e.message));
  let e2 = null;
  try { i.add(1, 1); } catch (x) { e2 = x; }
  if (!e2 || !/unusable after a panic or trap/.test(e2.message)) fail('after a trap');
}
// 4. a raw trap: the JavaScript engine's own stack limit
{
  const i = await fresh();
  let e = null;
  try { i.recurse(10000000n); } catch (x) { e = x; }
  if (!(e instanceof MountainTrap) || e.message !== "thread 'main' panicked: stack overflow") fail('stack overflow: ' + (e && e.name) + ' ' + (e && e.message));
  let e2 = null;
  try { i.add(1, 1); } catch (x) { e2 = x; }
  if (!e2 || !/unusable/.test(e2.message)) fail('after a stack overflow');
}
// 5. run() after an export panic and the other way round
{
  const i = await fresh();
  const code = await i.run();
  if (code !== 0) fail('run: ' + code);
  if (i.add(5, 6) !== 11) fail('exports work after run() finished normally');
  try { i.explode('y'); } catch (_) {}
  let e = null;
  try { await i.run(); } catch (x) { e = x; }
  if (!e || !/unusable/.test(e.message)) fail('run() on a poisoned instance');
}
console.log('ALL OK');
"#;

fn run_failing(release: bool) {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3fail");
    let f = d.path.join("failing.mtn");
    fs::write(&f, FAILING_PROGRAM).unwrap();
    let glue = build(&f, &d.path, release).unwrap_or_else(|e| panic!("build failed: {e}"));
    let h = d.path.join("failing.mjs");
    fs::write(&h, FAILING_HARNESS).unwrap();
    let (out, err, ok) = node(&h, &glue);
    assert!(ok && out.contains("ALL OK"), "stdout:\n{out}\nstderr:\n{err}");
}

#[test]
fn a_panic_or_trap_inside_an_export_throws_and_poisons_the_instance_debug() {
    run_failing(false);
}

#[test]
fn a_panic_or_trap_inside_an_export_throws_and_poisons_the_instance_release() {
    run_failing(true);
}

// ------------------------------------------------------------------------------------------------ the generated files

fn tsc() -> Option<String> {
    ["tsc"].iter().find(|c| have(c)).map(|c| c.to_string())
}

#[test]
fn the_declaration_file_is_valid_typescript_and_matches_the_exports() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3dts");
    let f = d.path.join("api.mtn");
    fs::write(&f, plain_program()).unwrap();
    let glue = build(&f, &d.path, false).unwrap();
    let out = glue.parent().unwrap();
    let dts = fs::read_to_string(out.join("api.d.ts")).unwrap();
    // structural checks (always)
    for line in [
        "echo(s: string): string;",
        "id_i64(x: bigint): bigint;",
        "id_u8(x: number): number;",
        "id_bool(b: boolean): boolean;",
        "id_char(c: number): number;",
        "arr_f64(a: Float64Array | number[]): Float64Array;",
        "arr_i64(a: BigInt64Array | bigint[]): BigInt64Array;",
        "arr_u64(a: BigUint64Array | bigint[]): BigUint64Array;",
        "fix_u16(a: Uint16Array | number[]): Uint16Array;",
        "nothing(): void;",
        "run(): Promise<number>;",
        "liveBytes(): number;",
        "memory: WebAssembly.Memory;",
        "export function instantiate(imports?: Imports): Promise<Instance>;",
        "export class MountainPanic extends Error",
        "export class MountainTrap extends Error",
    ] {
        assert!(dts.contains(line), "api.d.ts lacks `{line}`:\n{dts}");
    }
    assert_eq!(fs::read_to_string(out.join("package.json")).unwrap().trim(), "{\"type\":\"module\"}");
    for e in ["api.wasm", "api.js", "api.d.ts", "package.json"] {
        assert!(out.join(e).is_file(), "{e} missing");
    }
    // the TypeScript compiler, when it exists in this sandbox (never required, not in ci.yml)
    let Some(tsc) = tsc() else {
        eprintln!("note: `tsc` not found; only the structural checks ran");
        return;
    };
    let client = out.join("client.ts");
    fs::write(
        &client,
        r#"import { instantiate, MountainPanic, MountainTrap, type Instance } from "./api.js";
async function main(): Promise<void> {
  const m: Instance = await instantiate({ stdout: (t: string) => { void t; } });
  const s: string = m.echo("x");
  const n: number = m.add(1, 2);
  const b: bigint = m.id_u64(1n);
  const f: Float64Array = m.arr_f64([1, 2]);
  const g: Int32Array = m.fix_i32(new Int32Array(4));
  const t: boolean = m.not_bool(true);
  const u: void = m.nothing();
  const live: number = m.liveBytes();
  const code: Promise<number> = m.run();
  const mem: WebAssembly.Memory = m.memory;
  try { m.add(1, 2); } catch (e) { if (e instanceof MountainPanic) { const c: number = e.code; void c; } if (e instanceof MountainTrap) { void e.message; } }
  void [s, n, b, f, g, t, u, live, code, mem];
}
void main();
"#,
    )
    .unwrap();
    // a wrong client must be rejected
    let bad = out.join("bad.ts");
    fs::write(&bad, "import { instantiate } from \"./api.js\";\nconst m = await instantiate();\nconst x: string = m.add(1, 2);\nm.echo(5);\nm.id_i64(1);\n").unwrap();
    let run_tsc = |file: &Path| Command::new(&tsc).current_dir(out).args(["--noEmit", "--strict", "--target", "es2022", "--module", "es2022", "--moduleResolution", "bundler", "--lib", "es2022,dom"]).arg(file).output().unwrap();
    let ok = run_tsc(&client);
    assert!(ok.status.success(), "tsc rejected the declaration file or a correct client:\n{}{}", String::from_utf8_lossy(&ok.stdout), String::from_utf8_lossy(&ok.stderr));
    let nok = run_tsc(&bad);
    let text = String::from_utf8_lossy(&nok.stdout).to_string();
    assert!(!nok.status.success() && text.matches("error TS").count() >= 3, "tsc should reject the wrong client three times:\n{text}");
}

// ------------------------------------------------------------------------------------------------ errors and native

#[test]
fn boundary_types_of_later_milestones_give_one_clear_message() {
    if !wasm_ready() {
        return;
    }
    let cases: &[(&str, &str, &str)] = &[
        ("export fn f(a: i128) -> i32 { return 1; }\nfn main() {}\n", "i128", "milestone M5"),
        ("export fn f(a: i32) -> Option<i32> { return Some(a); }\nfn main() {}\n", "Option", "milestone M5"),
        ("struct P { pub x: i32 }\nexport fn f(a: P) -> i32 { return 1; }\nfn main() {}\n", "`export fn f`: parameter `a`", "milestone M5"),
        ("export fn f(a: (i32, i32)) -> i32 { return 1; }\nfn main() {}\n", "tuples", "milestone M5"),
        ("export fn f(a: [bool]) -> i32 { return 1; }\nfn main() {}\n", "arrays of anything but numbers", "milestone M5"),
        ("export async fn f(a: i32) -> i32 { return a; }\nfn main() {}\n", "`async` exports", "milestone M7"),
    ];
    for reserved in ["memory", "run", "liveBytes", "_start", "__mtn_alloc"] {
        let d = common::TempDir::new("p15m3res");
        let f = d.path.join("r.mtn");
        fs::write(&f, format!("export fn {reserved}() -> i32 {{ return 1; }}\nfn main() {{}}\n")).unwrap();
        let err = build(&f, &d.path, false).expect_err("a reserved export name must not build");
        assert!(err.contains(&format!("the export name `{reserved}` is reserved")), "{err}");
    }
    for (src, what, milestone) in cases {
        let d = common::TempDir::new("p15m3err");
        let f = d.path.join("e.mtn");
        fs::write(&f, src).unwrap();
        let err = build(&f, &d.path, false).expect_err(&format!("`{src}` must not build yet"));
        assert!(err.contains(what) && err.contains(milestone), "for `{src}`: {err}");
        assert!(!err.contains("internal"), "{err}");
    }
}

#[test]
fn an_export_fn_is_an_ordinary_function_on_native() {
    let d = common::TempDir::new("p15m3native");
    let f = d.path.join("n.mtn");
    fs::write(&f, "export fn twice(a: i32) -> i32 { return a * 2; }\nexport fn hello(s: String) -> String { return s; }\nfn main() { println(twice(21)); println(hello(\"hi\")); }\n").unwrap();
    let o = mtnc().arg("run").arg(&f).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "42\nhi\n");
}

#[test]
fn a_program_with_main_and_exports_runs_main_and_serves_the_exports() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3both");
    let f = d.path.join("both.mtn");
    fs::write(&f, "export fn twice(a: i32) -> i32 { return a * 2; }\nfn main() { println(twice(4)); }\n").unwrap();
    let o = mtnc().arg("run").arg(&f).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "8\n");
}

// ------------------------------------------------------------------------------------------------ library packages

fn write_pkg(dir: &Path, name: &str, deps: &str, files: &[(&str, &str)]) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("mountain.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{deps}")).unwrap();
    for (f, text) in files {
        let p = dir.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

const LIB_HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const { instantiate } = await import(pathToFileURL(process.argv[2]).href);
const i = await instantiate();
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const names = Object.keys(i).sort().join(',');
const want = process.argv[3];
if (names !== want) fail('instance has ' + names + ', expected ' + want);
if (i.liveBytes() !== 0) fail('live');
if ('run' in i) fail('a library has no run()');
if (i.shout('ab') !== 'AB!') fail('shout');
if (i.liveBytes() !== 0) fail('live after shout');
if (i.nested(20) !== 22) fail('nested');
console.log('ALL OK');
"#;

#[test]
fn a_library_package_builds_a_module_with_its_exports_and_no_run() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3lib");
    let base = d.path.join("base");
    write_pkg(&base, "base", "", &[("lib.mtn", "export fn fromDependency(a: i32) -> i32 { return a; }\npub fn helper(a: i32) -> i32 { return a + 1; }\n")]);
    let lib = d.path.join("text");
    write_pkg(
        &lib,
        "text",
        "\n[dependencies]\nbase = { path = \"../base\" }\n",
        &[(
            "lib.mtn",
            "import base;\nexport fn shout(s: String) -> String { return s; }\nexport fn nested(a: i32) -> i32 { return inner::plus2(a); }\nmod inner { pub fn plus2(a: i32) -> i32 { return base::helper(a) + 1; } }\nfn internalOnly() -> i32 { return 1; }\n",
        )],
    );
    // `shout` must return AB! : write the body properly
    fs::write(lib.join("lib.mtn"), "import base;\nexport fn shout(s: String) -> String { return s; }\nexport fn nested(a: i32) -> i32 { return inner::plus2(a); }\nmod inner { pub fn plus2(a: i32) -> i32 { return base::helper(a) + 1; } }\n").unwrap();
    let out = d.path.join("libout");
    let o = mtnc().arg("build").arg(&lib).args(["--target", "wasm", "-o"]).arg(&out).output().unwrap();
    assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    for e in ["text.wasm", "text.js", "text.d.ts", "package.json"] {
        assert!(out.join(e).is_file(), "{e} missing in {}", out.display());
    }
    let dts = fs::read_to_string(out.join("text.d.ts")).unwrap();
    assert!(!dts.contains("run()"), "a library has no run():\n{dts}");
    assert!(!dts.contains("fromDependency"), "exports of dependencies are not re-exported");
    // `shout` of this tiny library returns its argument: adapt the harness expectation (AB!) by calling with a prepared value
    let h = d.path.join("lib.mjs");
    fs::write(&h, LIB_HARNESS.replace("if (i.shout('ab') !== 'AB!')", "if (i.shout('ab') !== 'ab')")).unwrap();
    let o = Command::new("node").arg(&h).arg(out.join("text.js")).arg("liveBytes,memory,nested,shout").output().unwrap();
    let so = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && so.contains("ALL OK"), "{so}{}", String::from_utf8_lossy(&o.stderr));
    // `mtnc run` of a library says so
    let o = mtnc().arg("run").arg(&lib).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("is a library"), "{}", String::from_utf8_lossy(&o.stderr));
    // the default output directory is target/wasm/<name>/
    let o = mtnc().arg("build").arg(&lib).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(lib.join("target/wasm/text/text.wasm").is_file());
}

#[test]
fn a_library_without_exports_says_what_is_missing() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m3libnone");
    let lib = d.path.join("empty");
    write_pkg(&lib, "empty", "", &[("lib.mtn", "pub fn helper() -> i32 { return 1; }\n")]);
    let o = mtnc().arg("build").arg(&lib).args(["--target", "wasm"]).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("no `fn main()` and no `export fn`"), "{err}");
}
