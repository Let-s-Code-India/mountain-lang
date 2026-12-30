//! Phase 15 M6: concurrency on wasm (Document 21 §9.9): tasks, channels, select, actors, locks, generators and async
//! scheduled cooperatively on the one thread by `runtime/mtn_rt_wasm.c`.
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
    out.join(format!("{stem}.js"))
}

/// (stdout, stderr without the LIVE line, exit code, liveBytes)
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

fn run_source_wasm(src: &str, release: bool) -> (String, String, i32, u64) {
    let d = common::TempDir::new("p15m6");
    let f = d.path.join("prog.mtn");
    fs::write(&f, src).unwrap();
    let js = build_wasm(&f, &d.path, release);
    run_with_live(&js, &d.path)
}

fn native_out(src: &Path) -> (String, i32) {
    let o = mtnc().arg("run").arg(src).env("MTN_WORKERS", "1").output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), o.status.code().unwrap_or(-1))
}

/// Concurrency examples left out of the equality set, with the reason (Doc 21 §9.9 exit criterion + register 205).
/// `thread::spawnOS` is a compile error on wasm (Phase 22); `lockfree_stack` also packs a 48-bit address into `usize`.
const EXCLUDED: &[(&str, &str)] = &[
    ("atomic_cas_max", "thread::spawnOS"),
    ("atomic_counter", "thread::spawnOS"),
    ("atomic_doc14_increment", "thread::spawnOS"),
    ("atomic_pointer_shared", "thread::spawnOS"),
    ("atomic_spin_flag", "thread::spawnOS"),
    ("atomic_static", "thread::spawnOS"),
    ("channel_async_bridge", "thread::spawnOS"),
    ("channel_pipeline", "register 206: synchronous tasks that block nest on the one stack (owner/manager decision pending)"),
    ("lockfree_queue", "thread::spawnOS"),
    ("lockfree_stack", "thread::spawnOS; 48-bit mask literal does not fit the 32-bit usize"),
    ("mutex_counter", "thread::spawnOS"),
    ("os_threads", "thread::spawnOS"),
    ("select_two_sources", "thread::spawnOS"),
    ("spinlock_counter", "thread::spawnOS"),
];

fn examples(dir: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map(|x| x == "mtn").unwrap_or(false))
        .collect();
    v.sort();
    v
}

#[test]
fn the_concurrency_examples_print_the_same_and_free_everything_on_wasm() {
    if !wasm_ready() {
        return;
    }
    let mut units: Vec<PathBuf> = examples("concurrency")
        .into_iter()
        .filter(|p| !EXCLUDED.iter().any(|(n, _)| p.file_stem().unwrap().to_string_lossy() == *n))
        .collect();
    units.extend(["drop_tasks", "dyn_arc_send_sync", "dyn_send_box"].iter().map(|n| Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("examples/memory/{n}.mtn"))));
    assert_eq!(units.len(), 36 - EXCLUDED.len() + 3, "{units:?}");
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
                let name = u.file_stem().unwrap().to_string_lossy().to_string();
                let d = common::TempDir::new("p15m6ex");
                let js = build_wasm(u, &d.path, false);
                let (out, err, code, live) = run_with_live(&js, &d.path);
                let (nout, ncode) = native_out(u);
                if out != nout || code != ncode {
                    failures.lock().unwrap().push(format!("{name}: differs from native (wasm {code}, native {ncode}) {err}"));
                } else if live != 0 {
                    failures.lock().unwrap().push(format!("{name}: liveBytes() = {live}"));
                }
            });
        }
    });
    let f = failures.into_inner().unwrap();
    assert!(f.is_empty(), "{}", f.join("\n"));
}

#[test]
fn spawn_os_is_the_documented_compile_error_and_threads_say_phase_22() {
    for f in ["os_threads", "mutex_counter"] {
        let d = common::TempDir::new("p15m6os");
        let o = mtnc().arg("check").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("examples/concurrency/{f}.mtn"))).args(["--target", "wasm"]).output().unwrap();
        let _ = &d;
        let _ = o; // `check` accepts it on native semantics; the gate is at build time
    }
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m6os2");
    let o = mtnc().arg("build").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/concurrency/os_threads.mtn")).args(["--target", "wasm", "-o"]).arg(d.path.join("o")).output().unwrap();
    assert!(!o.status.success());
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(e.contains("`thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)"), "{e}");
    let o = mtnc().arg("build").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello.mtn")).args(["--target", "wasm", "--threads"]).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("Phase 22"), "{}", String::from_utf8_lossy(&o.stderr));
}

fn blocked_consumers(n: u32) -> String {
    format!(
        "fn consumer(rx: Receiver<i64>) -> i64 {{
    match rx.recv() {{
        Some(v) => v,
        None => 0,
    }}
}}
fn run(i: i64, n: i64) -> i64 {{
    if i > n {{ return 0; }}
    let (tx, rx) = channel::<i64>(1);
    let h = spawn move {{ consumer(rx) }};
    let rest = run(i + 1, n);
    tx.send(i);
    h.join() + rest
}}
fn main() {{ println(run(1, {})); }}
",
        n
    )
}

#[test]
fn load_1000_tasks_blocked_on_channels() {
    if !wasm_ready() {
        return;
    }
    for release in [false, true] {
        let (out, err, code, live) = run_source_wasm(&blocked_consumers(1000), release);
        assert_eq!((out.as_str(), code, live), ("500500\n", 0, 0), "release={release} {err}");
    }
}

#[test]
fn load_10000_async_tasks_suspended_at_once() {
    if !wasm_ready() {
        return;
    }
    let src = "async fn work(i: i32) -> i32 {
    await sleepMs(300);
    await yieldNow();
    await sleepMs(5);
    return i;
}
async fn spawner(n: i32) {
    let mut i = 0;
    while i < n { let h = spawn work(i); drop(h); i = i + 1; }
}
async fn main() { await spawner(10000); println(\"done\"); }";
    for release in [false, true] {
        let (out, err, code, live) = run_source_wasm(src, release);
        assert_eq!((out.as_str(), code, live), ("done\n", 0, 0), "release={release} {err}");
    }
}

#[test]
fn load_10000_sync_tasks_all_waiting_for_one_value_each() {
    if !wasm_ready() {
        return;
    }
    // 10,000 spawned tasks, each joined later: all are alive at once (queued, not started)
    let src = "fn job(i: i64) -> i64 { i * 2 }
fn run(i: i64, n: i64) -> i64 {
    if i > n { return 0; }
    let h = spawn move { job(i) };
    let rest = run(i + 1, n);
    h.join() + rest
}
fn main() { println(run(1, 10000)); }";
    let (out, err, code, live) = run_source_wasm(src, true);
    assert_eq!((out.as_str(), code, live), ("100010000\n", 0, 0), "{err}");
}

const PING_PONG_ASYNC: &str = "async fn pong(rx: Receiver<i64>, tx: Sender<i64>) -> i64 {
    let mut n: i64 = 0;
    loop {
        match await rx.recv() {
            Some(v) => { await tx.send(v + 1); n = n + 1; }
            None => { break; }
        }
    }
    n
}
async fn main() {
    let (atx, arx) = channel::<i64>(1);
    let (btx, brx) = channel::<i64>(1);
    let h = spawn pong(arx, btx);
    let mut v: i64 = 0;
    let mut i: i64 = 0;
    while i < 100000 {
        await atx.send(v);
        match await brx.recv() { Some(x) => { v = x; } None => { break; } }
        i = i + 1;
    }
    drop(atx);
    println(v);
    println(await h);
}";

#[test]
fn ping_pong_100000_messages_between_async_tasks() {
    if !wasm_ready() {
        return;
    }
    for release in [false, true] {
        let (out, err, code, live) = run_source_wasm(PING_PONG_ASYNC, release);
        assert_eq!((out.as_str(), code, live), ("100000\n100000\n", 0, 0), "release={release} {err}");
    }
}

const STACK_INVERSION: &str = "synchronous tasks are blocked inside each other: the task below could continue, but it sits under the task that is waiting (the wasm build without --threads has one call stack). Use `async` tasks, or the threaded build planned for Phase 22.";

const PING_PONG_SYNC: &str = "fn pong(rx: Receiver<i64>, tx: Sender<i64>) -> i64 {
    let mut n: i64 = 0;
    loop {
        match rx.recv() {
            Some(v) => { tx.send(v + 1); n = n + 1; }
            None => { break; }
        }
    }
    n
}
fn main() {
    let (atx, arx) = channel::<i64>(1);
    let (btx, brx) = channel::<i64>(1);
    let h = spawn move { pong(arx, btx) };
    let mut v: i64 = 0;
    let mut i: i64 = 0;
    while i < 100000 {
        atx.send(v);
        match brx.recv() { Some(x) => { v = x; } None => { break; } }
        i = i + 1;
    }
    drop(atx);
    println(v);
    println(h.join());
}";

/// KNOWN LIMIT (register 206, decision pending): a synchronous task that blocks sits on the one stack above the frame
/// it helped, so the blocked frame below cannot continue; the runtime reports the deadlock instead of hanging.
#[test]
fn known_limit_synchronous_ping_pong_hits_the_stack_inversion_panic() {
    if !wasm_ready() {
        return;
    }
    let (_out, err, code, _l) = run_source_wasm(PING_PONG_SYNC, false);
    assert_eq!(code, 101, "{err}");
    assert!(err.contains(&format!("thread 'main' panicked: {STACK_INVERSION}")), "{err}");
    assert!(!err.contains("deadlock: no task can make progress"), "{err}");
}

/// KNOWN LIMIT (Doc 21 §9.9 rule 6): the pipeline of synchronous tasks over bounded channels.
#[test]
fn known_limit_channel_pipeline_hits_the_stack_inversion_panic() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("p15m6pipe");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/concurrency/channel_pipeline.mtn");
    let js = build_wasm(&src, &d.path, false);
    let (out, err, code, _l) = run_with_live(&js, &d.path);
    assert_eq!(code, 101, "{err}");
    assert_eq!(out, "");
    assert!(err.contains(&format!("thread 'main' panicked: {STACK_INVERSION}")), "{err}");
}

#[test]
fn a_deadlock_ends_with_the_panic_and_exit_101_never_a_hang() {
    if !wasm_ready() {
        return;
    }
    let src = "fn main() {
    let (tx, rx) = channel::<i64>(1);
    println(\"waiting\");
    match rx.recv() { Some(v) => { println(v); } None => { println(\"closed\"); } }
    drop(tx);
}";
    let t = std::time::Instant::now();
    let (out, err, code, _live) = run_source_wasm(src, false);
    assert!(t.elapsed().as_secs() < 30);
    assert_eq!(out, "waiting\n");
    assert_eq!(code, 101, "{err}");
    assert!(err.contains("thread 'main' panicked: deadlock: no task can make progress"), "{err}");
    assert!(!err.contains("blocked inside each other"), "{err}");
    // two tasks waiting for each other's locks of a channel
    let src2 = "fn a(rx: Receiver<i64>, tx: Sender<i64>) -> i64 { match rx.recv() { Some(v) => { tx.send(v); v } None => 0 } }
fn main() {
    let (t1, r1) = channel::<i64>(1);
    let (t2, r2) = channel::<i64>(1);
    let h = spawn move { a(r1, t2) };
    let x = match r2.recv() { Some(v) => v, None => 0 };
    println(x);
    println(h.join());
    drop(t1);
}";
    let (_o, err, code, _l) = run_source_wasm(src2, false);
    assert!(!err.contains("blocked inside each other"), "{err}");
    assert_eq!(code, 101, "{err}");
    assert!(err.contains("deadlock: no task can make progress"), "{err}");
}

#[test]
fn a_panic_in_a_task_is_exit_101_and_main_waits_for_all_tasks() {
    if !wasm_ready() {
        return;
    }
    let (out, err, code, _l) = run_source_wasm("fn boom() -> i64 { panic(\"task failed\"); 1 }\nfn main() { let h = spawn move { boom() }; println(\"before\"); println(h.join()); }\n", false);
    assert_eq!(code, 101, "{err}");
    assert!(err.contains("panicked: task failed"), "{err}");
    assert_eq!(out, "before\n");
    // a task nobody joins still runs to the end before the process exits
    let (out, err, code, live) = run_source_wasm("fn say() { println(\"late\"); }\nfn main() { let h = spawn move { say() }; drop(h); println(\"main done\"); }\n", false);
    assert_eq!((out.as_str(), code, live), ("main done\nlate\n", 0, 0), "{err}");
}

#[test]
fn sleep_waits_for_the_clock_while_other_tasks_run() {
    if !wasm_ready() {
        return;
    }
    let src = "async fn nap(ms: u64) -> u64 { await sleepMs(ms); ms }
async fn main() {
    let a = spawn nap(120);
    let b = spawn nap(30);
    println(await b);
    println(await a);
}";
    let t = std::time::Instant::now();
    let (out, err, code, live) = run_source_wasm(src, false);
    assert_eq!((out.as_str(), code, live), ("30\n120\n", 0, 0), "{err}");
    assert!(t.elapsed().as_millis() >= 100);
}

#[test]
fn a_dyn_type_at_the_boundary_names_phase_16_a2() {
    let d = common::TempDir::new("p15m6dyn");
    let f = d.path.join("d.mtn");
    fs::write(&f, "trait Shape { fn area(borrow self) -> i32; }\nexport fn f(cb: Box<dyn Shape>) -> i32 { return 1; }\nfn main() {}\n").unwrap();
    let o = mtnc().arg("check").arg(&f).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success());
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(e.contains("function values of this kind arrive with Phase 16 (A2)"), "{e}");
}
