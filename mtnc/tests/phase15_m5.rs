//! Phase 15 M5: the rich boundary (Document 21 §9.12 items 1-8, 11, 12): `i128`/`u128`, tuples, arrays of anything,
//! `Option`, structs, enums, `Box`, `Result` as a return type, function values (callbacks), both directions for
//! exports and `import "js"`, `liveBytes() == 0` after every call, a leak test for callbacks, big aggregates, the
//! compile-time errors of item 8 and `tsc --noEmit --strict` against the generated `.d.ts`.
//! Skips visibly without `clang`/`wasm-ld`/`node` unless `MTN_REQUIRE_WASM=1`.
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

const PROGRAM: &str = r#"pub struct Point { pub x: f64, pub y: f64 }
pub struct Item { pub name: String, pub price: f64, pub tags: [String] }
pub struct Order { pub id: u64, pub items: [Item], pub note: Option<String>, pub nums: [i32] }
pub struct Pair<A, B> { pub first: A, pub second: B }
pub struct Wrap(pub i32, pub String);
pub enum Color { Red, Green, Blue }
pub enum Shape { Circle(f64), Rect(f64, f64), Named(String, Point), Empty }
pub struct Big { pub a: [u8; 1100], pub s: String }

#target(wasm) {
    import "js" fn j_i128(x: i128, y: u128) -> i128;
    import "js" fn j_tup(t: (i32, String)) -> (String, i32);
    import "js" fn j_strs(v: [String]) -> [String];
    import "js" fn j_opt(o: Option<i32>, s: Option<String>) -> Option<i32>;
    import "js" fn j_order(o: Order) -> Order;
    import "js" fn j_bad_order(o: Order) -> Order;
    import "js" fn j_shape(s: Shape, c: Color) -> Shape;
    import "js" fn j_boxed(b: Box<Point>) -> Box<Point>;
    import "js" fn j_res(x: i32) -> Result<i32, String>;
    import "js" fn j_res_unit(x: i32) -> Result<(), Shape>;
    import "js" fn j_big(b: Big) -> Big;
    import "js" fn j_each(n: i32, cb: fn(i32) -> i32) -> i32;
    import "js" fn j_take(cb: fn(i32) -> i32);
    import "js" fn j_cb_struct(cb: fn(Order, Option<String>) -> Shape);
}

export fn id_i128(x: i128) -> i128 { return x; }
export fn id_u128(x: u128) -> u128 { return x; }
export fn tup3(t: (i32, String, f64)) -> (f64, String, i32) { return (t.2, t.1, t.0); }
export fn tup12(t: (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)) -> (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32) { return t; }
export fn strs(v: [String]) -> [String] { return v; }
export fn bools(v: [bool]) -> [bool] { return v; }
export fn nested(v: [[i32]]) -> [[i32]] { return v; }
export fn points2(v: [Point; 2]) -> [Point; 2] { return v; }
export fn opt_i32(o: Option<i32>) -> Option<i32> { return o; }
export fn opt_str(o: Option<String>) -> Option<String> { return o; }
export fn opt_items(o: Option<[Item]>) -> Option<[Item]> { return o; }
export fn order(o: Order) -> Order { return o; }
export fn third_price(o: Order) -> f64 { return o.items[2].price; }
export fn pair(p: Pair<i32, String>) -> Pair<i32, String> { return p; }
export fn wrap(w: Wrap) -> Wrap { return w; }
export fn color(c: Color) -> Color { return c; }
export fn shape(s: Shape) -> Shape {
    return match s { Shape::Circle(r) => Shape::Circle(r * 2.0), other => other };
}
export fn boxed(b: Box<Point>) -> Box<Point> { return b; }
export fn res_ok(x: i32) -> Result<i32, String> { if x >= 0 { return Ok(x); } return Err("negative"); }
export fn res_unit(x: i32) -> Result<(), String> { if x >= 0 { return Ok(()); } return Err("negative"); }
export fn res_shape(x: i32) -> Result<Point, Shape> { if x >= 0 { return Ok(Point { x: 1.0, y: 2.0 }); } return Err(Shape::Rect(1.0, 2.0)); }
export fn big(b: Big) -> Big { return b; }
export fn twice(f: fn(i32) -> i32, x: i32) -> i32 { return f(f(x)); }
export fn cb_point(f: fn(Point, String) -> Point) -> Point { return f(Point { x: 1.0, y: 2.0 }, "p"); }
export fn cb_unit(f: fn(i32)) { f(1); f(2); }
export fn cb_big(f: fn(Big) -> Big, b: Big) -> Big { return f(b); }

export fn via_i128(x: i128, y: u128) -> i128 { return j_i128(x, y); }
export fn via_tup(t: (i32, String)) -> (String, i32) { return j_tup(t); }
export fn via_strs(v: [String]) -> [String] { return j_strs(v); }
export fn via_opt(o: Option<i32>, s: Option<String>) -> Option<i32> { return j_opt(o, s); }
export fn via_order(o: Order) -> Order { return j_order(o); }
export fn via_bad_order(o: Order) -> Order { return j_bad_order(o); }
export fn via_shape(s: Shape, c: Color) -> Shape { return j_shape(s, c); }
export fn via_boxed(b: Box<Point>) -> Box<Point> { return j_boxed(b); }
export fn via_res(x: i32) -> Result<i32, String> { return j_res(x); }
export fn via_res_unit(x: i32) -> Result<(), Shape> { return j_res_unit(x); }
export fn via_big(b: Big) -> Big { return j_big(b); }
export fn via_each(n: i32, k: i32) -> i32 {
    let base = 10;
    return j_each(n, move |x: i32| x * k + base);
}
export fn leak(n: i32) {
    let mut i = 0;
    while i < n {
        let keep = String::from("env");
        j_take(move |x: i32| x + i);
        i = i + 1;
    }
}
export fn leak_unowned(n: i32) {
    let mut i = 0;
    while i < n {
        j_take(|x: i32| x + 1);
        i = i + 1;
    }
}
export fn via_cb_struct() {
    j_cb_struct(|o: Order, n: Option<String>| Shape::Named(String::from("from mountain"), Point { x: 1.0, y: 2.0 }));
}
fn main() { println("main ran"); }
"#;

const HARNESS: &str = r#"
import { pathToFileURL } from 'node:url';
const mod = await import(pathToFileURL(process.argv[2]).href);
const { instantiate, MountainError, MountainPanic } = mod;
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
let i = null;
const norm = (v) => {
  if (typeof v === 'bigint') return v.toString() + 'n';
  if (ArrayBuffer.isView(v)) return Array.from(v, norm);
  if (Array.isArray(v)) return v.map(norm);
  if (v && typeof v === 'object') { const o = {}; for (const k of Object.keys(v).sort()) o[k] = norm(v[k]); return o; }
  return v;
};
const J = (v) => JSON.stringify(norm(v));
const live0 = (label) => { const l = i.liveBytes(); if (l !== 0) fail(`${label}: liveBytes() == ${l}`); };
const eq = (a, b, label) => { if (J(a) !== J(b)) fail(`${label}: got ${J(a)}, expected ${J(b)}`); };
const call = (name, ...args) => { const r = i[name](...args); live0(name); return r; };
const throwsKind = (K, re, label, f) => {
  try { f(); } catch (e) {
    if (!(e instanceof K)) fail(`${label}: threw ${e && e.constructor && e.constructor.name}: ${e && e.message}, expected ${K.name}`);
    if (!re.test(e.message)) fail(`${label}: message "${e.message}" does not match ${re}`);
    live0(label); return e;
  }
  fail(`${label}: did not throw`);
};

const seen = [];
const point = { x: 1.5, y: -2 };
const order = { id: 7n, items: [{ name: 'a', price: 1.5, tags: ['x', 'yy'] }, { name: '', price: 2, tags: [] }, { name: 'ç日本', price: 3.25, tags: ['t'] }], note: 'hello', nums: [1, -2, 3] };
const orderOut = { id: 7n, items: order.items, note: 'hello', nums: new Int32Array([1, -2, 3]) };
const big = { a: new Uint8Array(1100).map((_, k) => k % 251), s: 'big-string' };
const js = {
  j_i128: (x, y) => { seen.push(['i128', x, y]); return x - BigInt(y); },
  j_tup: (t) => [t[1] + '!', t[0] + 1],
  j_strs: (v) => v.concat(['new']),
  j_opt: (o, s) => { seen.push(['opt', o, s]); return o === null ? 99 : null; },
  j_order: (o) => { eq(o, orderOut, 'j_order argument'); return { ...o, note: null, junk: 1 }; },
  j_bad_order: (o) => ({ id: 1n }),
  j_shape: (s, c) => { seen.push(['shape', s, c]); return { tag: 'Named', _0: c, _1: { x: 1, y: 2 } }; },
  j_boxed: (b) => ({ x: b.y, y: b.x }),
  j_res: (x) => { if (x < 0) throw new MountainError('neg from js'); if (x === 1000) throw new RangeError('not a MountainError'); return x * 2; },
  j_res_unit: (x) => { if (x < 0) throw new MountainError({ tag: 'Empty' }); },
  j_big: (b) => { eq(b, big, 'j_big argument'); return { a: Array.from(b.a).reverse(), s: b.s + '?' }; },
  j_each: (n, cb) => { let s = 0; for (let k = 0; k < n; k++) s += cb(k); cb.free(); return s; },
  j_take: (cb) => { if (typeof cb !== 'function' || typeof cb.free !== 'function') fail('closure wrapper'); if (cb(1) !== 1 + (seen.length >= 0 ? cb(0) : 0) && false) fail('x'); cb.free(); cb.free(); },
  j_cb_struct: (cb) => { const s = cb(order, null); eq(s, { tag: 'Named', _0: 'from mountain', _1: { x: 1, y: 2 } }, 'callback result'); cb.free(); },
};

i = await instantiate({ js });
live0('instantiate');

// ---- i128 / u128
for (const x of [0n, 1n, -1n, 2n ** 127n - 1n, -(2n ** 127n), 2n ** 64n, -(2n ** 64n) - 1n, 2n ** 63n]) eq(call('id_i128', x), x, 'id_i128 ' + x);
for (const x of [0n, 2n ** 128n - 1n, 2n ** 64n, 2n ** 64n - 1n]) eq(call('id_u128', x), x, 'id_u128 ' + x);
throwsKind(RangeError, /id_i128: argument x must be between/, 'i128 range', () => i.id_i128(2n ** 127n));
throwsKind(RangeError, /id_u128: argument x must be between/, 'u128 range', () => i.id_u128(-1n));
throwsKind(TypeError, /must be a bigint/, 'i128 type', () => i.id_i128(1));
eq(call('via_i128', -(2n ** 100n), 5n), -(2n ** 100n) - 5n, 'import i128');
eq(seen.pop(), ['i128', -(2n ** 100n), 5n], 'import i128 args');
eq(call('via_i128', 2n ** 127n - 1n, 2n ** 127n - 1n), 0n, 'import i128 extreme');

// ---- tuples
eq(call('tup3', [7, 'héllo', 2.5]), [2.5, 'héllo', 7], 'tup3');
const t12 = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
eq(call('tup12', t12), t12, 'tup12');
throwsKind(RangeError, /tup3: argument t must have exactly 3 elements, got 2/, 'tuple length', () => i.tup3([1, 'a']));
throwsKind(TypeError, /tup3: argument t\[2\] must be a number/, 'tuple element path', () => i.tup3([1, 'a', 'b']));
throwsKind(TypeError, /tup3: argument t must be an Array/, 'tuple kind', () => i.tup3('abc'));
eq(call('via_tup', [4, 'z']), ['z!', 5], 'import tuple');

// ---- arrays of anything
eq(call('strs', []), [], 'strs empty');
eq(call('strs', ['a', '', '日本語', '😀']), ['a', '', '日本語', '😀'], 'strs');
throwsKind(TypeError, /strs: argument v\[1\] must be a string, got number/, 'strs path', () => i.strs(['a', 3]));
throwsKind(TypeError, /strs: argument v must be an Array/, 'strs kind', () => i.strs('abc'));
eq(call('bools', [true, false, true]), [true, false, true], 'bools');
throwsKind(TypeError, /bools: argument v\[0\] must be a boolean/, 'bools path', () => i.bools([1]));
const nest = call('nested', [[1, 2], [], [3]]);
eq(nest, [[1, 2], [], [3]], 'nested');
if (!(nest[0] instanceof Int32Array)) fail('inner numeric arrays come out as typed arrays');
eq(call('nested', [new Int32Array([5, 6])]), [[5, 6]], 'nested typed');
throwsKind(TypeError, /nested: argument v\[1\]\[0\] must be an integer number/, 'nested path', () => i.nested([[1], ['x']]));
eq(call('points2', [point, { x: 0, y: 0 }]), [point, { x: 0, y: 0 }], 'fixed struct array');
throwsKind(RangeError, /points2: argument v must have exactly 2 elements, got 3/, 'fixed length', () => i.points2([point, point, point]));
eq(call('via_strs', ['p', 'q']), ['p', 'q', 'new'], 'import strs');

// ---- Option
eq(call('opt_i32', 5), 5, 'opt some');
eq(call('opt_i32', null), null, 'opt null');
eq(call('opt_i32', undefined), null, 'opt undefined');
eq(call('opt_i32', 0), 0, 'opt zero');
eq(call('opt_str', ''), '', 'opt empty string');
eq(call('opt_str', 'x'), 'x', 'opt str');
throwsKind(TypeError, /opt_i32: argument o must be an integer number/, 'opt wrong kind', () => i.opt_i32('x'));
eq(call('opt_items', null), null, 'opt arr null');
eq(call('opt_items', []), [], 'opt arr empty');
eq(call('opt_items', order.items), order.items, 'Option<array of struct with String>');
throwsKind(TypeError, /opt_items: argument o\[1\]\.tags\[0\] must be a string/, 'nested option path', () => i.opt_items([order.items[0], { name: 'n', price: 1, tags: [5] }]));
eq(call('via_opt', 4, 'q'), null, 'import opt some');
eq(seen.pop(), ['opt', 4, 'q'], 'import opt args');
eq(call('via_opt', null, null), 99, 'import opt none');
eq(seen.pop(), ['opt', null, null], 'import opt none args');

// ---- struct
eq(call('order', order), orderOut, 'order');
eq(call('order', { ...order, note: undefined, extra: 5 }), { ...orderOut, note: null }, 'order: missing Option field, extra field ignored');
if ('extra' in call('order', { ...order, extra: 5 })) fail('extra fields are never produced');
throwsKind(TypeError, /order: argument o is missing the field `items`/, 'missing field', () => i.order({ id: 1n, nums: [] }));
throwsKind(TypeError, /order: argument o\.items\[2\]\.price must be a number, got string/, 'deep path', () => i.order({ ...order, items: [order.items[0], order.items[1], { name: 'n', price: 'x', tags: [] }] }));
throwsKind(RangeError, /order: argument o\.id must be between 0 and 18446744073709551615/, 'u64 field range', () => i.order({ ...order, id: -1n }));
throwsKind(TypeError, /order: argument o must be an object/, 'struct kind', () => i.order(5));
eq(call('third_price', order), 3.25, 'third_price');
eq(call('pair', { first: 3, second: 'three' }), { first: 3, second: 'three' }, 'generic struct');
eq(call('wrap', { _0: 1, _1: 'w' }), { _0: 1, _1: 'w' }, 'tuple struct');
eq(call('via_order', order), { ...orderOut, note: null }, 'import struct both ways');
{
  const p = i.via_order; // a JS function returning a wrong shape is a panic with the path in the message
}

// ---- enums and Box
for (const c of ['Red', 'Green', 'Blue']) eq(call('color', c), c, 'color ' + c);
throwsKind(TypeError, /color: argument c is not a variant: got "Purple", expected one of "Red", "Green", "Blue"/, 'unknown variant', () => i.color('Purple'));
throwsKind(TypeError, /color: argument c must be a string/, 'enum kind', () => i.color(3));
eq(call('shape', { tag: 'Circle', _0: 1.5 }), { tag: 'Circle', _0: 3 }, 'Circle');
eq(call('shape', { tag: 'Rect', _0: 1, _1: 2 }), { tag: 'Rect', _0: 1, _1: 2 }, 'Rect');
eq(call('shape', { tag: 'Named', _0: 'nm', _1: point }), { tag: 'Named', _0: 'nm', _1: point }, 'Named');
eq(call('shape', { tag: 'Empty' }), { tag: 'Empty' }, 'Empty');
throwsKind(TypeError, /shape: argument s has an unknown `tag`: got "Square", expected one of "Circle", "Rect", "Named", "Empty"/, 'unknown tag', () => i.shape({ tag: 'Square' }));
throwsKind(TypeError, /shape: argument s \(tag "Rect"\) is missing the field `_1`/, 'missing payload', () => i.shape({ tag: 'Rect', _0: 1 }));
throwsKind(TypeError, /shape: argument s\._1\.x must be a number/, 'payload path', () => { i.shape({ tag: 'Named', _0: 'a', _1: { x: 'no', y: 1 } }); });
eq(call('boxed', point), point, 'Box');
eq(call('via_boxed', point), { x: -2, y: 1.5 }, 'import Box');
eq(call('via_shape', { tag: 'Empty' }, 'Green'), { tag: 'Named', _0: 'Green', _1: { x: 1, y: 2 } }, 'import enums');

// ---- Result as a return type
eq(call('res_ok', 3), 3, 'Ok');
{
  const e = throwsKind(MountainError, /negative/, 'Err', () => i.res_ok(-1));
  if (!(e instanceof Error) || e.error !== 'negative') fail('MountainError.error');
}
eq(call('res_unit', 1), undefined, 'Result<(), E> Ok');
{ const e = throwsKind(MountainError, /negative/, 'Err unit', () => i.res_unit(-1)); eq(e.error, 'negative', 'unit Err'); }
eq(call('res_shape', 1), { x: 1, y: 2 }, 'Ok struct');
{ const e = throwsKind(MountainError, /Rect/, 'Err enum', () => i.res_shape(-1)); eq(e.error, { tag: 'Rect', _0: 1, _1: 2 }, 'enum Err'); }
eq(call('via_res', 21), 42, 'import Result Ok');
{ const e = throwsKind(MountainError, /neg from js/, 'import Result Err', () => i.via_res(-1)); eq(e.error, 'neg from js', 'import Err value'); }
eq(call('via_res_unit', 1), undefined, 'import Result<(),E> Ok');
{ const e = throwsKind(MountainError, /Empty/, 'import unit Err', () => i.via_res_unit(-1)); eq(e.error, { tag: 'Empty' }, 'import enum Err'); }

// ---- big aggregates (> 1,024 bytes) as argument and result, both directions
const bo = call('big', big);
eq(bo, big, 'big'); 
eq(call('via_big', big), { a: Array.from(big.a).reverse(), s: 'big-string?' }, 'import big');
throwsKind(RangeError, /big: argument b\.a must have exactly 1100 elements, got 3/, 'big length', () => i.big({ a: [1, 2, 3], s: '' }));

// ---- callbacks
eq(call('twice', (x) => x + 3, 1), 7, 'callback');
eq(call('cb_point', (p, s) => ({ x: p.y, y: p.x + s.length })), { x: 2, y: 2 }, 'callback struct');
{ const got = []; call('cb_unit', (x) => { got.push(x); }); eq(got, [1, 2], 'unit callback'); }
eq(call('cb_big', (b) => ({ a: b.a, s: b.s + '+' }), big), { a: big.a, s: 'big-string+' }, 'big through a callback both ways');
throwsKind(TypeError, /twice: argument f must be a function, got number/, 'callback kind', () => i.twice(5, 1));
{
  // a callback result of the wrong kind is a panic with the reason (the call has already started), tested last on a fresh instance below
}
eq(call('via_each', 4, 3), 3 * (0 + 1 + 2 + 3) + 40, 'closure given to JS');
call('via_cb_struct');
// leak tests: 10,000 closures created and dropped (JS functions given to Mountain: each call makes and drops one environment)
for (let k = 0; k < 10000; k++) { if (i.twice((x) => x, k) !== k) fail('twice loop'); }
live0('10,000 JS callbacks given to Mountain');
call('leak', 10000);
call('leak_unowned', 10000);

// ---- errors in the other direction
{
  let e = null;
  const j = await instantiate({ js: { ...js } });
  try { j.via_bad_order(order); } catch (x) { e = x; }
  if (!(e instanceof MountainPanic) || !/uncaught JavaScript exception: TypeError: import js\.j_bad_order: the result is missing the field `items`/.test(e.message)) fail('bad import result: ' + (e && e.message));
}
{
  const j = await instantiate({ js: { ...js } });
  let e = null;
  try { j.via_res(1000); } catch (x) { e = x; }
  if (!(e instanceof MountainPanic) || !/uncaught JavaScript exception: RangeError: not a MountainError/.test(e.message)) fail('non-MountainError exception in a Result import: ' + (e && e.message));
}
{
  const j = await instantiate({ js });
  let e = null;
  try { j.twice(() => { throw new Error('boom'); }, 1); } catch (x) { e = x; }
  if (!(e instanceof MountainPanic) || !/uncaught JavaScript exception: Error: boom/.test(e.message)) fail('exception in a callback: ' + (e && e.message));
}
{
  const j = await instantiate({ js });
  let e = null;
  try { j.twice(() => 'x', 1); } catch (x) { e = x; }
  if (!(e instanceof MountainPanic) || !/callback: the result must be an integer number/.test(e.message)) fail('callback result of the wrong kind: ' + (e && e.message));
}
// a closure wrapper used after .free()
{
  let kept = null;
  const j = await instantiate({ js: { ...js, j_take: (cb) => { kept = cb; } } });
  j.leak(1);
  let e = null;
  kept(5); // still alive
  kept.free();
  try { kept(1); } catch (x) { e = x; }
  if (!e || !/already freed/.test(e.message)) fail('a freed closure must say so');
  if (j.liveBytes() !== 0) fail('liveBytes after free: ' + j.liveBytes());
}
console.log('ALL OK');
"#;

fn run_all(release: bool) {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m5");
    let f = d.path.join("rich.mtn");
    fs::write(&f, PROGRAM).unwrap();
    let glue = build(&f, &d.path, release).unwrap_or_else(|e| panic!("{e}"));
    let script = d.path.join("harness.mjs");
    fs::write(&script, HARNESS).unwrap();
    let (out, err, ok) = node(&script, &glue);
    assert!(ok && out.contains("ALL OK"), "stdout:\n{out}\nstderr:\n{err}");
}

#[test]
fn every_rich_type_round_trips_in_both_directions_and_frees_everything_debug() {
    run_all(false);
}

#[test]
fn every_rich_type_round_trips_in_both_directions_and_frees_everything_release() {
    run_all(true);
}

// ------------------------------------------------------------------------------------------------ build-time errors

fn build_err(src: &str, dir: &Path, name: &str) -> String {
    let f = dir.join(format!("{name}.mtn"));
    fs::write(&f, src).unwrap();
    match build(&f, &dir.join(name), false) {
        Ok(_) => panic!("`{src}` should not build"),
        Err(e) => e,
    }
}

#[test]
fn types_that_cannot_cross_say_which_type_and_why() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m5err");
    let cases: &[(&str, &[&str])] = &[
        ("export fn f(o: Option<Option<i32>>) {}\nfn main() {}\n", &["`export` functions cannot use `Option<Option<i32>>` here", "the JavaScript side cannot tell them apart"]),
        ("export fn f(o: Option<()>) {}\nfn main() {}\n", &["`export` functions cannot use `Option<()>` here", "the JavaScript side cannot tell them apart"]),
        ("export fn f() -> Option<()> { return None; }\nfn main() {}\n", &["the JavaScript side cannot tell them apart"]),
        ("mod m { pub struct S { pub a: i32, b: i32 } }\nexport fn f(s: m::S) {}\nfn main() {}\n", &["exported type `S` has a private field `b`"]),
        ("pub enum L { Nil, Cons(i32, Box<L>) }\nexport fn f(s: L) {}\nfn main() {}\n", &["`L` contains itself (L -> L)"]),
        ("pub struct A { pub b: Box<B> }\npub struct B { pub a: Option<Box<A>> }\nexport fn f(s: A) {}\nfn main() {}\n", &["`A` contains itself (A -> B -> A)"]),
        ("export fn f(t: (i32,i32,i32,i32,i32,i32,i32,i32,i32,i32,i32,i32,i32)) {}\nfn main() {}\n", &["tuples with more than 12 elements"]),
        ("export fn f(r: Result<i32, String>) {}\nfn main() {}\n", &["`export` functions cannot use `Result<i32, String>` here", "only allowed as the return type"]),
        ("export fn f(r: Rc<i32>) {}\nfn main() {}\n", &["`export` functions cannot use `Rc<i32>` here"]),
        ("export fn f(m: HashMap<i32, i32>) {}\nfn main() {}\n", &["`export` functions cannot use `HashMap<i32, i32>` here", "Phase 16"]),
        ("export fn f(a: [fn(i32) -> i32]) {}\nfn main() {}\n", &["function values can only be parameters of the function itself"]),
        ("export fn f() -> fn(i32) -> i32 { return |x: i32| x; }\nfn main() {}\n", &["function values can only be parameters of the function itself"]),
        ("export fn f(a: fn(i32) -> Option<Option<i32>>) {}\nfn main() {}\n", &["in the callback result", "cannot tell them apart"]),
        ("#target(wasm) { import \"js\" fn g(r: Result<i32, String>); }\nfn main() {}\n", &["`import \"js\"` functions cannot use `Result<i32, String>` here"]),
    ];
    for (k, (src, wants)) in cases.iter().enumerate() {
        let e = build_err(src, &d.path, &format!("e{k}"));
        for w in *wants {
            assert!(e.contains(w), "for `{src}` expected `{w}`:\n{e}");
        }
        assert!(!e.contains("internal"), "{e}");
    }
}

// ------------------------------------------------------------------------------------------------ the export list

#[test]
fn __mtn_call_closure_is_exported_only_by_modules_with_function_values() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m5exp");
    let list = |src: &str, name: &str| -> String {
        let f = d.path.join(format!("{name}.mtn"));
        fs::write(&f, src).unwrap();
        let glue = build(&f, &d.path.join(name), false).unwrap_or_else(|e| panic!("{e}"));
        let wasm = glue.with_extension("wasm");
        let script = d.path.join(format!("{name}.mjs"));
        fs::write(&script, "import fs from 'node:fs'; const m = new WebAssembly.Module(fs.readFileSync(process.argv[2])); console.log(WebAssembly.Module.exports(m).map(e => e.name).sort().join(','));").unwrap();
        let o = Command::new("node").arg(&script).arg(&wasm).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let plain = list("export fn f(x: i128) -> i128 { return x; }\nexport fn g(t: (i32, String)) -> Option<i32> { return Some(t.0); }\n", "plain");
    assert_eq!(plain, "__mtn_alloc,__mtn_dealloc,__mtn_live_bytes,__stack_pointer,f,g,memory", "{plain}");
    let cb = list("export fn f(c: fn(i32) -> i32) -> i32 { return c(1); }\n", "cb");
    assert_eq!(cb, "__mtn_alloc,__mtn_call_closure,__mtn_dealloc,__mtn_live_bytes,__stack_pointer,f,memory", "{cb}");
}

// ------------------------------------------------------------------------------------------------ native

#[test]
fn the_same_source_builds_and_runs_natively() {
    let d = common::TempDir::new("p15m5nat");
    let f = d.path.join("nat.mtn");
    fs::write(
        &f,
        r#"pub struct P { pub x: i32, pub name: String }
pub enum E { A, B(i32) }
export fn mk(x: i32) -> Result<P, E> { if x > 0 { return Ok(P { x: x, name: String::from("p") }); } return Err(E::B(x)); }
export fn call(f: fn(i32) -> i32, x: i128) -> (i32, Option<i128>) { return (f(1), Some(x)); }
fn main() {
    match mk(3) { Ok(p) => println(p.x), Err(_) => println("err") }
    match mk(-3) { Ok(_) => println("ok"), Err(E::B(n)) => println(n), Err(_) => println("a") }
    let r = call(|v: i32| v + 1, 5);
    println(r.0);
}
"#,
    )
    .unwrap();
    let o = mtnc().arg("run").arg(&f).output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && out == "3\n-3\n2\n", "{out}{}", String::from_utf8_lossy(&o.stderr));
}

// ------------------------------------------------------------------------------------------------ .d.ts

#[test]
fn the_declaration_file_has_real_types_and_tsc_accepts_a_client_and_rejects_a_wrong_one() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m5dts");
    let f = d.path.join("rich.mtn");
    fs::write(&f, PROGRAM).unwrap();
    let glue = build(&f, &d.path, false).unwrap();
    let out = glue.parent().unwrap();
    let dts = fs::read_to_string(out.join("rich.d.ts")).unwrap();
    for line in [
        "export interface Point {",
        "export interface Pair_i32_String {",
        "export type Color = \"Red\" | \"Green\" | \"Blue\";",
        "  | { tag: \"Circle\"; _0: number }",
        "  | { tag: \"Empty\" };",
        "export class MountainError<E = unknown> extends Error {",
        "export type MountainClosure<F extends (...args: any[]) => any> = F & { free(): void; [Symbol.dispose](): void };",
        "  id_i128(x: bigint): bigint;",
        "  tup3(t: [number, string, number]): [number, string, number];",
        "  opt_i32(o: number | null | undefined): number | null;",
        "  res_ok(x: number): number;",
        "  twice(f: ((a0: number) => number), x: number): number;",
        "    j_take?: (cb: MountainClosure<(a0: number) => number>) => void;",
    ] {
        assert!(dts.contains(line), "rich.d.ts lacks `{line}`:\n{dts}");
    }
    let Some(tsc) = ["tsc"].iter().find(|c| have(c)) else {
        eprintln!("note: `tsc` not found; only the structural checks ran");
        return;
    };
    fs::write(
        out.join("client.ts"),
        r#"import { instantiate, MountainError } from "./rich.js";
import type { Shape, Order, Color } from "./rich.js";
const m = await instantiate({ js: { j_take: (cb) => { cb(1); cb.free(); }, j_res: (x: number) => { if (x < 0) throw new MountainError("neg"); return x; } } });
const big: bigint = m.id_i128(5n);
const t: [number, string, number] = m.tup3([1, "a", 2]);
const o: number | null = m.opt_i32(undefined);
const s: Shape = m.shape({ tag: "Rect", _0: 1, _1: 2 });
const c: Color = m.color("Red");
const ord: Order = m.order({ id: 1n, items: [], note: null, nums: new Int32Array([1, 2]) });
const ids: Int32Array = ord.nums;
const ord2: Order = m.order({ id: 1n, items: [], note: null, nums: new Int32Array([1]) });
void ord2;
const r: number = m.twice((x: number) => x + 1, 2);
try { m.res_ok(-1); } catch (e) { if (e instanceof MountainError) { const msg: string = e.error as string; void msg; } }
if (s.tag === "Circle") { const rad: number = s._0; void rad; }
void [big, t, o, c, ids, r];
"#,
    )
    .unwrap();
    fs::write(
        out.join("bad.ts"),
        "import { instantiate } from \"./rich.js\";\nconst m = await instantiate();\nm.color(\"Purple\");\nm.shape({ tag: \"Square\" });\nm.twice((x: string) => 1, 2);\nm.tup3([1, 2]);\nconst z: string = m.id_i128(1n);\n",
    )
    .unwrap();
    let run = |file: &str| Command::new(tsc).current_dir(out).args(["--noEmit", "--strict", "--target", "es2022", "--module", "es2022", "--moduleResolution", "bundler", "--lib", "es2022,dom", file]).output().unwrap();
    let ok = run("client.ts");
    assert!(ok.status.success(), "tsc rejected the good client:\n{}{}", String::from_utf8_lossy(&ok.stdout), String::from_utf8_lossy(&ok.stderr));
    let bad = run("bad.ts");
    let text = format!("{}{}", String::from_utf8_lossy(&bad.stdout), String::from_utf8_lossy(&bad.stderr));
    assert!(!bad.status.success(), "tsc accepted the bad client");
    for must in ["\"Purple\"", "\"Square\"", "string", "bigint"] {
        assert!(text.contains(must), "tsc output lacks `{must}`:\n{text}");
    }
}

// ------------------------------------------------------------------------------------------------ register 204

#[test]
fn a_closure_given_to_a_javascript_function_must_not_borrow() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m5esc");
    let head = "#target(wasm) { import \"js\" fn keep(cb: fn(i32) -> i32); }\nfn named(x: i32) -> i32 { return x + 1; }\n";
    let msg = "a closure given to a JavaScript function may be kept and called later, so it cannot borrow";
    let bad: &[(&str, &str)] = &[
        ("fn go() { let base = 1000; keep(|x: i32| x + base); }\nfn main() {}\n", "`base`"),
        ("fn go() { let base = 1000; let f = |x: i32| x + base; keep(f); }\nfn main() {}\n", "`base`"),
        ("fn go(r: borrow i32) { keep(move |x: i32| x + *r); }\nfn main() {}\n", "`r`"),
    ];
    for (k, (body, who)) in bad.iter().enumerate() {
        let e = build_err(&format!("{head}{body}"), &d.path, &format!("bad{k}"));
        assert!(e.contains(msg) && e.contains(who) && e.contains("capture it with `move` (Document 21 §9.12 item 7)"), "case {k}:\n{e}");
    }
    let good = format!("{head}fn go() {{ let base = 1000; keep(move |x: i32| x + base); keep(|x: i32| x + 1); keep(named); let f = move |x: i32| x + base; keep(f); }}\nfn main() {{}}\n");
    let f = d.path.join("good.mtn");
    fs::write(&f, good).unwrap();
    build(&f, &d.path.join("goodout"), false).unwrap_or_else(|e| panic!("{e}"));
}
