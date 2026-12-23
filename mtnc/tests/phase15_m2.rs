//! Phase 15 M2: the wasm allocator (Document 21 §9.8): size classes, page runs, `liveBytes()`, out of memory, `--release`.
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

/// builds `src` for wasm into `dir/out` and returns the path of the `.js` glue
fn build_wasm(src: &Path, dir: &Path, release: bool) -> PathBuf {
    let out = dir.join("out");
    let mut c = mtnc();
    c.arg("build").arg(src).args(["--target", "wasm", "-o"]).arg(&out);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "build failed: {}", String::from_utf8_lossy(&o.stderr));
    let stem = src.file_stem().unwrap().to_string_lossy().to_string();
    let js = out.join(format!("{stem}.js"));
    assert!(js.is_file(), "missing {}", js.display());
    js
}

/// runs the glue of a built program under node; returns (stdout, stderr without the LIVE line, exit code, liveBytes)
fn run_with_live(js: &Path, dir: &Path) -> (String, String, i32, u64) {
    let h = dir.join("harness.mjs");
    let code = format!(
        "import {{ instantiate }} from {:?};\nconst i = await instantiate();\nconst c = await i.run();\nprocess.stderr.write('LIVE ' + i.liveBytes() + '\\n');\nprocess.exit(c);\n",
        format!("file://{}", js.display())
    );
    fs::write(&h, code).unwrap();
    let o = Command::new("node").arg(&h).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    let mut live = u64::MAX;
    let mut rest = String::new();
    for l in err.lines() {
        if let Some(n) = l.strip_prefix("LIVE ") {
            live = n.trim().parse().unwrap();
        } else {
            rest.push_str(l);
            rest.push('\n');
        }
    }
    (String::from_utf8_lossy(&o.stdout).to_string(), rest, o.status.code().unwrap_or(-1), live)
}

fn native_out(src: &Path) -> (String, i32) {
    let o = mtnc().arg("run").arg(src).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), o.status.code().unwrap_or(-1))
}

/// the 16 memory examples that need no scheduler (the other 3 join at M6)
const NEEDS_M6: &[&str] = &["drop_tasks.mtn", "dyn_arc_send_sync.mtn", "dyn_send_box.mtn"];

fn memory_examples() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/memory"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map(|x| x == "mtn").unwrap_or(false))
        .filter(|p| !NEEDS_M6.iter().any(|n| p.ends_with(n)))
        .collect();
    v.sort();
    v
}

#[test]
fn memory_examples_print_the_same_and_free_everything_on_wasm() {
    if !wasm_ready() {
        return;
    }
    let units = memory_examples();
    assert_eq!(units.len(), 16, "{units:?}");
    let failures = std::sync::Mutex::new(Vec::<String>::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if i >= units.len() {
                    break;
                }
                let u = &units[i];
                let d = common::TempDir::new("p15m2");
                let js = build_wasm(u, &d.path, false);
                let (out, err, code, live) = run_with_live(&js, &d.path);
                let (nout, ncode) = native_out(u);
                let name = u.file_name().unwrap().to_string_lossy().to_string();
                if out != nout || code != ncode {
                    failures.lock().unwrap().push(format!("{name}: output differs from native (wasm code {code}, native {ncode}) {err}"));
                } else if live != 0 {
                    failures.lock().unwrap().push(format!("{name}: liveBytes() == {live} at the end, expected 0"));
                }
            });
        }
    });
    let f = failures.into_inner().unwrap();
    assert!(f.is_empty(), "{}", f.join("\n"));
}

#[test]
fn a_program_that_leaks_on_purpose_shows_live_bytes() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m2leak");
    let f = d.path.join("leak.mtn");
    fs::write(&f, "fn main() {\n    unsafe {\n        let raw = alloc(sizeOf::<i32>() * 4, alignOf::<i32>()) as *mut i32;\n        *raw = 5;\n    }\n    println(\"done\");\n}\n").unwrap();
    let o = mtnc().arg("check").arg(&f).output().unwrap();
    assert!(o.status.success(), "the leak program does not compile: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let js = build_wasm(&f, &d.path, false);
    let (out, _err, code, live) = run_with_live(&js, &d.path);
    assert_eq!((out.as_str(), code), ("done\n", 0));
    assert!(live > 0, "a leaked Box must show as live bytes, got {live}");
}

#[test]
fn the_allocator_survives_a_model_check_inside_wasm() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m2alloc");
    let js = build_wasm(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello.mtn"), &d.path, false);
    let wasm = js.with_extension("wasm");
    let h = d.path.join("model.mjs");
    fs::write(&h, ALLOC_MODEL_JS).unwrap();
    let o = Command::new("node").arg(&h).arg(&wasm).output().unwrap();
    let so = String::from_utf8_lossy(&o.stdout);
    let se = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "model check failed:\n{so}\n{se}");
    assert!(so.contains("ALL OK"), "{so}");
}

#[test]
fn every_module_exports_the_allocator_and_live_bytes() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m2exp");
    let js = build_wasm(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello.mtn"), &d.path, false);
    let h = d.path.join("exp.mjs");
    fs::write(
        &h,
        "import fs from 'node:fs';\nconst m = new WebAssembly.Module(fs.readFileSync(process.argv[2]));\nconsole.log(WebAssembly.Module.exports(m).map(e => e.name).sort().join(','));\n",
    )
    .unwrap();
    let o = Command::new("node").arg(&h).arg(js.with_extension("wasm")).output().unwrap();
    let s = String::from_utf8_lossy(&o.stdout).to_string();
    for n in ["__mtn_alloc", "__mtn_dealloc", "__mtn_live_bytes", "_start", "memory"] {
        assert!(s.trim().split(',').any(|e| e == n), "export {n} missing: {s}");
    }
}

#[test]
fn release_builds_are_smaller_and_run_the_same() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m2rel");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello.mtn");
    let dbg = d.path.join("dbg");
    let rel = d.path.join("rel");
    fs::create_dir_all(&dbg).unwrap();
    fs::create_dir_all(&rel).unwrap();
    let a = build_wasm(&src, &dbg, false);
    let b = build_wasm(&src, &rel, true);
    let (sa, sb) = (fs::metadata(a.with_extension("wasm")).unwrap().len(), fs::metadata(b.with_extension("wasm")).unwrap().len());
    eprintln!("hello.wasm: debug {sa} bytes, release {sb} bytes");
    assert!(sb <= sa, "release {sb} > debug {sa}");
    let o = mtnc().arg("run").arg(&src).args(["--target", "wasm", "--release"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "Hello, Mountain!\n");
}

const ALLOC_MODEL_JS: &str = r#"
import fs from 'node:fs';
const bytes = fs.readFileSync(process.argv[2]);
class Exit extends Error { constructor(c) { super('exit ' + c); this.code = c; } }
let errText = '';
function make() {
  errText = '';
  let mem = null;
  const host = {
    write: (fd, p, n) => { if (fd === 2) errText += Buffer.from(new Uint8Array(mem.buffer, p, n)).toString(); return n; },
    exit: (c) => { throw new Exit(c); },
    nowMs: () => 0,
    fmtF64: () => 0,
  };
  const inst = new WebAssembly.Instance(new WebAssembly.Module(bytes), { mtn_host: host });
  mem = inst.exports.memory;
  return inst.exports;
}
let seed = 12345;
const rnd = (n) => { seed = (Math.imul(seed, 1103515245) + 12345) >>> 0; return Math.floor((seed / 4294967296) * n); };
const fail = (m) => { console.log('FAIL: ' + m); process.exit(1); };
const live = new Map(); // ptr -> {size, align, fill}
let sorted = [];        // ptrs sorted, for the overlap check
function classSize(size) { for (const c of [16,32,48,64,96,128,192,256,384,512,768,1024,1536,2048]) if (size <= c) return c; return null; }
function granted(size, align) { const c = (align <= 16) ? classSize(size) : null; return c ?? Math.ceil(size / 4096) * 4096; }

function check(x, size, align, label) {
  const p = x.__mtn_alloc(size, align);
  if (p % Math.max(16, align) !== 0) fail(`${label}: pointer ${p} is not aligned to ${Math.max(16, align)}`);
  const g = granted(size, Math.max(align, 16));
  // overlap against the neighbours in address order
  let lo = 0, hi = sorted.length;
  while (lo < hi) { const m = (lo + hi) >> 1; if (sorted[m] < p) lo = m + 1; else hi = m; }
  if (lo > 0) { const q = sorted[lo - 1]; if (q + live.get(q).g > p) fail(`${label}: block ${p} overlaps ${q}`); }
  if (lo < sorted.length) { const q = sorted[lo]; if (p + g > q) fail(`${label}: block ${p}+${g} overlaps ${q}`); }
  sorted.splice(lo, 0, p);
  const fill = (rnd(250) + 1);
  new Uint8Array(x.memory.buffer, p, size).fill(fill);
  live.set(p, { size, align, fill, g });
  return p;
}
function release(x, p, label) {
  const b = live.get(p);
  const v = new Uint8Array(x.memory.buffer, p, b.size);
  for (let i = 0; i < b.size; i += Math.max(1, (b.size >> 4))) if (v[i] !== b.fill) fail(`${label}: contents of ${p} changed at ${i}`);
  if (v[b.size - 1] !== b.fill) fail(`${label}: tail of ${p} changed`);
  x.__mtn_dealloc(p, b.size, b.align);
  live.delete(p);
  const k = sorted.indexOf(p); sorted.splice(k, 1);
}
function expectLive(x, label) {
  let sum = 0; for (const b of live.values()) sum += b.g;
  const got = x.__mtn_live_bytes();
  if (got !== sum) fail(`${label}: live bytes ${got}, model says ${sum}`);
}
function everythingReturned(x, label) {
  expectLive(x, label);
  if (live.size !== 0) fail(label + ': model not empty');
  // after everything is freed one block nearly as large as the whole memory must fit without growing
  const before = x.memory.buffer.byteLength;
  const want = before - 11534336; // the 10 MiB stack, the data and the first pages stay out (1.1 MiB margin)
  const p = x.__mtn_alloc(want, 16);
  if (x.memory.buffer.byteLength !== before) fail(`${label}: memory grew (${before} -> ${x.memory.buffer.byteLength}); freed memory was not coalesced`);
  x.__mtn_dealloc(p, want, 16);
  if (x.__mtn_live_bytes() !== 0) fail(label + ': live bytes not 0 at the end');
}

// 1. random mix of small, medium and large blocks with several alignments
{
  const x = make();
  const aligns = [16, 16, 16, 16, 32, 64, 256, 4096, 65536];
  for (let step = 0; step < 60000; step++) {
    const r = rnd(100);
    if (live.size > 0 && (r < 48 || live.size > 1500)) {
      const keys = sorted; release(x, keys[rnd(keys.length)], 'random');
    } else {
      const k = rnd(100);
      const size = k < 80 ? 1 + rnd(2048) : k < 95 ? 2049 + rnd(30000) : 30000 + rnd(300000);
      check(x, size, aligns[rnd(aligns.length)], 'random');
    }
    if (step % 5000 === 0) expectLive(x, 'random step ' + step);
  }
  expectLive(x, 'random end');
  while (live.size) release(x, sorted[rnd(sorted.length)], 'drain');
  everythingReturned(x, 'random');
  console.log('random mix ok, memory ' + x.memory.buffer.byteLength);
}

// 2. every class boundary: each size from 1 to 2200 keeps its contents and alignment
{
  const x = make();
  for (let s = 1; s <= 2200; s++) check(x, s, 16, 'sizes');
  expectLive(x, 'sizes');
  while (live.size) release(x, sorted[0], 'sizes');
  everythingReturned(x, 'sizes');
  console.log('size boundaries ok');
}

// 3. one million small allocations and frees
{
  const x = make();
  const batch = [];
  let total = 0;
  const startMem = x.memory.buffer.byteLength;
  for (let round = 0; round < 1000; round++) {
    batch.length = 0;
    for (let i = 0; i < 1000; i++) { const s = ((round * 1000 + i) * 7919) % 2048 + 1; batch.push([x.__mtn_alloc(s, 16), s]); total++; }
    // free in a scrambled order
    for (let i = 0; i < batch.length; i++) { const [p, s] = batch[(i * 389) % batch.length]; x.__mtn_dealloc(p, s, 16); }
  }
  if (total !== 1000000) fail('count');
  if (x.__mtn_live_bytes() !== 0) fail('1M: live bytes ' + x.__mtn_live_bytes());
  if (x.memory.buffer.byteLength > startMem + 8 * 65536) fail('1M: memory kept growing: ' + startMem + ' -> ' + x.memory.buffer.byteLength);
  console.log('1,000,000 small blocks ok');
}

// 4. fragmentation: free every other block, then allocate blocks that only fit after coalescing
{
  const x = make();
  const ps = [];
  for (let i = 0; i < 200; i++) ps.push(check(x, 8192, 16, 'frag')); // 2 pages each
  for (let i = 0; i < 200; i += 2) release(x, ps[i], 'frag');
  for (let i = 1; i < 200; i += 2) release(x, ps[i], 'frag');
  expectLive(x, 'frag');
  const before = x.memory.buffer.byteLength;
  const big = check(x, 200 * 8192, 16, 'frag-big');
  if (x.memory.buffer.byteLength !== before) fail('frag: neighbours were not merged, memory grew');
  release(x, big, 'frag-big');
  everythingReturned(x, 'frag');
  console.log('fragmentation ok');
}

// 5. growth past several memory.grow steps, contents kept across the growth
{
  const x = make();
  const start = x.memory.buffer.byteLength;
  const ps = [];
  for (let i = 0; i < 48; i++) ps.push(check(x, 1 << 20, i % 3 === 0 ? 65536 : 16, 'grow'));
  const grown = x.memory.buffer.byteLength;
  if (grown < start + 40 * (1 << 20)) fail('grow: memory did not grow enough: ' + grown);
  expectLive(x, 'grow');
  for (const p of ps) release(x, p, 'grow');
  everythingReturned(x, 'grow');
  console.log('growth ok: ' + start + ' -> ' + grown);
}

// 6. out of memory is the panic "out of memory", exit code 101
for (const [size, label] of [[0xFFFFF000, 'whole address space'], [0xFFFFFFF0, 'size overflow']]) {
  const x = make();
  let code = null;
  try { x.__mtn_alloc(size, 16); } catch (e) { if (e instanceof Exit) code = e.code; else throw e; }
  if (code !== 101) fail('oom ' + label + ': exit code ' + code);
  if (errText !== "thread 'main' panicked: out of memory\n") fail('oom ' + label + ': message ' + JSON.stringify(errText));
}
console.log('out of memory ok');
console.log('ALL OK');
"#;
