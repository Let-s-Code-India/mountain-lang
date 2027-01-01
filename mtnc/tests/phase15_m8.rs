//! Phase 15 M8: integration of the wasm target with packages, the CLI (`--emit-ir`, output directories, missing
//! tools), the examples/README, robustness probes and the allocator bookkeeping test.
//! Wasm tests skip visibly when `clang`, `wasm-ld` or `node` is missing, unless `MTN_REQUIRE_WASM=1` is set.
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

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// copies a directory tree (no `target`, no `.git`)
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            copy_tree(&p, &to.join(&name));
        } else {
            fs::copy(&p, to.join(&name)).unwrap();
        }
    }
}

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn golden(name: &str) -> String {
    fs::read_to_string(manifest_dir().join("tests/golden14").join(format!("{name}.out"))).unwrap()
}

fn run_target(dir: &Path, target: &str, extra: &[&str]) -> Output {
    mtnc().arg("run").arg(dir).args(["--target", target]).args(extra).output().unwrap()
}

// ---------------------------------------------------------------------------------------------------------------
// 1. packages on wasm
// ---------------------------------------------------------------------------------------------------------------

/// the seven binary package examples that do not need OS threads
const BINARY_PACKAGES: [&str; 7] = ["bank", "chain_app", "collision", "inventory", "shapes", "store", "trading_app"];
const LIBRARY_PACKAGES: [&str; 4] = ["kit", "trading_lib", "chain_base", "chain_mid"];

#[test]
fn every_binary_package_example_runs_on_wasm_with_the_native_output() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8pk");
    copy_tree(&manifest_dir().join("examples/packages"), &t.path);
    for p in BINARY_PACKAGES {
        let dir = t.path.join(p);
        let native = run_target(&dir, "native", &[]);
        assert!(native.status.success(), "{p} native: {}", text(&native));
        let wasm = run_target(&dir, "wasm", &[]);
        assert!(wasm.status.success(), "{p} wasm: {}", text(&wasm));
        assert_eq!(out(&native), out(&wasm), "{p}: wasm output differs from native");
        assert_eq!(out(&wasm), golden(p), "{p}: output differs from the golden file");
        // `build` writes the module into target/wasm/<name> and needs no `node`
        let b = mtnc().arg("build").arg(&dir).args(["--target", "wasm"]).output().unwrap();
        assert!(b.status.success(), "{p} build: {}", text(&b));
        assert!(dir.join("target/wasm").join(p).join(format!("{p}.wasm")).is_file(), "{p}: no .wasm in target/wasm/{p}");
    }
}

#[test]
fn every_library_example_checks_and_builds_for_wasm() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8lib");
    copy_tree(&manifest_dir().join("examples/packages"), &t.path);
    for p in LIBRARY_PACKAGES {
        let dir = t.path.join(p);
        // as they are: they check for wasm; none has an `export`, so Document 21 §9.1 refuses to make a module of it
        let c = mtnc().arg("check").arg(&dir).args(["--target", "wasm"]).output().unwrap();
        assert!(c.status.success(), "{p} check: {}", text(&c));
        let o = mtnc().arg("build").arg(&dir).args(["--target", "wasm"]).output().unwrap();
        assert!(!o.status.success() && text(&o).contains("a wasm module needs an entry point or at least one `export` item"), "{p}: {}", text(&o));
        assert!(!dir.join("target").exists(), "{p}: a failed build left a target directory");
        // with one `export` (what a library meant for JavaScript has) the whole library is compiled and linked
        let lib = dir.join("lib.mtn");
        let mut src = fs::read_to_string(&lib).unwrap();
        src.push_str("\n#target(wasm) {\n    export fn probe() -> i32 { return 7; }\n}\n");
        fs::write(&lib, src).unwrap();
        let o = mtnc().arg("build").arg(&dir).args(["--target", "wasm"]).output().unwrap();
        assert!(o.status.success(), "{p}: {}", text(&o));
        let w = dir.join("target/wasm").join(p).join(format!("{p}.wasm"));
        assert!(w.is_file(), "{p}: {} missing", w.display());
        let js = fs::read_to_string(dir.join("target/wasm").join(p).join(format!("{p}.js"))).unwrap();
        assert!(js.contains("probe"), "{p}: the glue does not export `probe`");
        // a library has no `main`: there is nothing to run
        let o = mtnc().arg("run").arg(&dir).args(["--target", "wasm"]).output().unwrap();
        assert!(!o.status.success() && text(&o).contains("is a library"), "{p}: {}", text(&o));
        // and the native build of the same library still checks
        let o = mtnc().arg("check").arg(&dir).output().unwrap();
        assert!(o.status.success(), "{p} native check: {}", text(&o));
    }
}

#[test]
fn the_kit_library_works_on_wasm_through_a_binary_package() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8kit");
    copy_tree(&manifest_dir().join("examples/packages"), &t.path);
    put(&t.path, "kitapp/mountain.toml", "[package]\nname = \"kitapp\"\nversion = \"0.1.0\"\n\n[dependencies]\nkit = { path = \"../kit\" }\n");
    put(
        &t.path,
        "kitapp/main.mtn",
        "import kit;\nfn main() {\n    let c = kit::new_counter();\n    let d = kit::share(borrow c);\n    kit::add(borrow c, 5);\n    kit::add(borrow d, 6);\n    let f = |x: i64| x * 3;\n    println(kit::read(borrow c));\n    println(kit::apply(borrow f, 14));\n}\n",
    );
    let dir = t.path.join("kitapp");
    let n = run_target(&dir, "native", &[]);
    assert!(n.status.success(), "{}", text(&n));
    let w = run_target(&dir, "wasm", &[]);
    assert!(w.status.success(), "{}", text(&w));
    assert_eq!(out(&n), "11\n42\n");
    assert_eq!(out(&w), out(&n));
}

#[test]
fn a_target_item_inside_a_dependency_is_resolved_for_the_target_being_built() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8dep");
    put(&t.path, "lib/mountain.toml", "[package]\nname = \"place\"\nversion = \"0.1.0\"\n");
    put(
        &t.path,
        "lib/lib.mtn",
        r#"#target(native) {
    pub fn platform() -> String { return String::from("native"); }
}
#target(wasm) {
    pub fn platform() -> String { return String::from("wasm"); }
}
pub fn shout() -> String {
    let mut s = String::from("running on ");
    #target(wasm) {
        s = String::from("running on the web: ");
    }
    return s;
}
"#,
    );
    put(&t.path, "app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nplace = { path = \"../lib\" }\n");
    put(&t.path, "app/main.mtn", "import place;\nfn main() {\n    println(place::shout());\n    println(place::platform());\n}\n");
    let app = t.path.join("app");
    let n = run_target(&app, "native", &[]);
    assert!(n.status.success(), "{}", text(&n));
    assert_eq!(out(&n), "running on \nnative\n");
    let w = run_target(&app, "wasm", &[]);
    assert!(w.status.success(), "{}", text(&w));
    assert_eq!(out(&w), "running on the web: \nwasm\n");
    // `check` agrees for both targets
    for tg in ["native", "wasm"] {
        let c = mtnc().arg("check").arg(&app).args(["--target", tg]).output().unwrap();
        assert!(c.status.success(), "check {tg}: {}", text(&c));
    }
}

#[test]
fn a_git_dependency_builds_and_runs_on_wasm() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8git");
    let repo = t.path.join("repos/glib");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git must be installed to run these tests");
        assert!(o.status.success(), "git {:?}: {}", args, text(&o));
    };
    git(&["init", "-q"]);
    put(&repo, "mountain.toml", "[package]\nname = \"glib\"\nversion = \"1.0.0\"\n");
    put(&repo, "lib.mtn", "pub fn v() -> i32 { return 41; }\n#target(wasm) {\n    pub fn extra() -> i32 { return 1; }\n}\n#target(native) {\n    pub fn extra() -> i32 { return 1; }\n}\n");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "one"]);
    git(&["tag", "v1.0.0"]);
    put(&t.path, "app/mountain.toml", &format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nglib = {{ git = \"{}\", tag = \"v1.0.0\" }}\n", repo.display()));
    put(&t.path, "app/main.mtn", "import glib;\nfn main() { println(glib::v() + glib::extra()); }\n");
    let app = t.path.join("app");
    let home = t.path.join("home");
    let run = |target: &str| {
        mtnc().arg("run").arg(&app).args(["--target", target]).env("MTN_HOME", &home).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap()
    };
    let n = run("native");
    assert!(n.status.success(), "{}", text(&n));
    let lock_native = fs::read(app.join("mountain.lock")).unwrap();
    let w = run("wasm");
    assert!(w.status.success(), "{}", text(&w));
    assert_eq!(out(&n), "42\n");
    assert_eq!(out(&w), "42\n");
    assert_eq!(lock_native, fs::read(app.join("mountain.lock")).unwrap(), "the lock changed when the other target was built");
    // the other order: no lock at all, wasm first
    fs::remove_file(app.join("mountain.lock")).unwrap();
    let w = run("wasm");
    assert!(w.status.success(), "{}", text(&w));
    assert_eq!(lock_native, fs::read(app.join("mountain.lock")).unwrap(), "a wasm build wrote a different lock than a native build");
    // and `--locked` works for both
    for tg in ["native", "wasm"] {
        let o = mtnc().arg("build").arg(&app).args(["--target", tg, "--locked"]).env("MTN_HOME", &home).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(o.status.success(), "--locked {tg}: {}", text(&o));
    }
}

#[test]
fn mountain_lock_is_byte_identical_after_native_and_wasm_builds() {
    if !wasm_ready() {
        return;
    }
    for (pkg, with_lock) in [("trading_app", false), ("chain_app", false), ("shapes", false), ("trading_app", true)] {
        let a = common::TempDir::new("m8lka");
        let b = common::TempDir::new("m8lkb");
        for d in [&a, &b] {
            copy_tree(&manifest_dir().join("examples/packages"), &d.path);
            if !with_lock {
                let _ = fs::remove_file(d.path.join(pkg).join("mountain.lock"));
            }
        }
        let na = mtnc().arg("build").arg(a.path.join(pkg)).args(["--target", "native"]).output().unwrap();
        assert!(na.status.success(), "{pkg}: {}", text(&na));
        let wb = mtnc().arg("build").arg(b.path.join(pkg)).args(["--target", "wasm"]).output().unwrap();
        assert!(wb.status.success(), "{pkg}: {}", text(&wb));
        let la = fs::read(a.path.join(pkg).join("mountain.lock")).ok();
        let lb = fs::read(b.path.join(pkg).join("mountain.lock")).ok();
        assert_eq!(la, lb, "{pkg}: lock differs between a native and a wasm build");
        // building the other target afterwards does not touch it
        let wa = mtnc().arg("build").arg(a.path.join(pkg)).args(["--target", "wasm", "--locked"]).output().unwrap();
        assert!(wa.status.success(), "{pkg}: {}", text(&wa));
        assert_eq!(la, fs::read(a.path.join(pkg).join("mountain.lock")).ok());
        let nb = mtnc().arg("build").arg(b.path.join(pkg)).args(["--target", "native", "--locked"]).output().unwrap();
        assert!(nb.status.success(), "{pkg}: {}", text(&nb));
        assert_eq!(lb, fs::read(b.path.join(pkg).join("mountain.lock")).ok());
        if pkg != "shapes" {
            assert!(la.is_some(), "{pkg}: expected a lock file");
        }
    }
}

#[test]
fn the_package_that_needs_os_threads_gives_the_spawn_os_error_through_the_package_path() {
    let t = common::TempDir::new("m8os");
    copy_tree(&manifest_dir().join("examples/packages"), &t.path);
    let dir = t.path.join("concurrent_pipeline");
    // wasm: `check` and `build` both fail, naming the function and the file, with no module written
    let outdir = t.path.join("never");
    for cmd in ["check", "build"] {
        let mut c = mtnc();
        c.arg(cmd).arg(&dir).args(["--target", "wasm"]);
        if cmd == "build" {
            c.arg("-o").arg(&outdir);
        }
        let o = c.output().unwrap();
        let all = text(&o);
        assert!(!o.status.success(), "{cmd}: {all}");
        assert!(all.contains("type error in `main`: `thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)"), "{cmd}: {all}");
        assert!(all.contains("--> main.mtn (root module)"), "{cmd}: {all}");
        assert!(!all.contains("panicked"), "{cmd}: {all}");
    }
    assert!(!outdir.exists(), "a failed build left an output directory");
    assert!(!dir.join("target").exists(), "a failed build left a target directory");
    // native is fine
    let n = mtnc().arg("check").arg(&dir).output().unwrap();
    assert!(n.status.success(), "{}", text(&n));
    // the same call inside a dependency shows the dependency's package, path and file like any other error
    put(&t.path, "dep/lib/mountain.toml", "[package]\nname = \"threads\"\nversion = \"0.1.0\"\n");
    put(&t.path, "dep/lib/lib.mtn", "pub fn go() -> i32 {\n    let t = thread::spawnOS(move || 1);\n    return t.join();\n}\n");
    put(&t.path, "dep/app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nthreads = { path = \"../lib\" }\n");
    put(&t.path, "dep/app/main.mtn", "import threads;\nfn main() { println(threads::go()); }\n");
    let o = mtnc().arg("build").arg(t.path.join("dep/app")).args(["--target", "wasm"]).output().unwrap();
    let all = text(&o);
    assert!(!o.status.success(), "{all}");
    assert!(all.contains("type error in `threads::go`: `thread::spawnOS` needs OS threads"), "{all}");
    assert!(all.contains("--> package `threads` (../lib) lib.mtn (root module)"), "{all}");
    let n = mtnc().arg("build").arg(t.path.join("dep/app")).output().unwrap();
    assert!(n.status.success(), "{}", text(&n));
}

// ---------------------------------------------------------------------------------------------------------------
// 2. `--emit-ir --target wasm` and the output directory rules (Document 21 §9.1)
// ---------------------------------------------------------------------------------------------------------------

const HELLO: &str = "fn main() { println(\"Hello, Mountain!\"); }\n";

#[test]
fn emit_ir_for_wasm_shows_the_wasm32_triple_and_data_layout_and_needs_no_tools() {
    let t = common::TempDir::new("m8ir");
    put(&t.path, "hello.mtn", HELLO);
    // no wasm tool is needed to print the IR: an empty PATH must do
    let o = mtnc().arg("build").arg(t.path.join("hello.mtn")).args(["--target", "wasm", "--emit-ir"]).env("PATH", "").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let ir = out(&o);
    assert!(ir.contains("target triple = \"wasm32-unknown-unknown\""), "{ir}");
    assert!(ir.contains("target datalayout = \"e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-n32:64-S128-ni:1:10:20\""), "{ir}");
    assert!(ir.contains("define "), "{ir}");
    assert!(!t.path.join("hello-wasm").exists(), "--emit-ir wrote an output directory");
    // native IR is a different triple
    let n = mtnc().arg("build").arg(t.path.join("hello.mtn")).arg("--emit-ir").output().unwrap();
    assert!(!out(&n).contains("wasm32"), "native IR names wasm32");
    // and for a package, with a dependency
    let p = common::TempDir::new("m8irp");
    copy_tree(&manifest_dir().join("examples/packages"), &p.path);
    let o = mtnc().arg("build").arg(p.path.join("trading_app")).args(["--target", "wasm", "--emit-ir"]).env("PATH", "").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(out(&o).contains("target triple = \"wasm32-unknown-unknown\""));
    assert!(!p.path.join("trading_app/target").exists());
}

#[test]
fn output_directory_rules() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8out");
    let hello = t.path.join("hello.mtn");
    put(&t.path, "hello.mtn", HELLO);
    let build = |args: &[&Path]| {
        let mut c = mtnc();
        c.arg("build").arg(&hello).args(["--target", "wasm"]);
        for a in args {
            c.arg("-o").arg(a);
        }
        c.output().unwrap()
    };
    // default: next to the source, `<stem>-wasm`
    let o = build(&[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(t.path.join("hello-wasm/hello.wasm").is_file());
    // an existing directory: files are added, other files stay
    let ex = t.path.join("existing");
    put(&t.path, "existing/other.txt", "keep");
    let o = build(&[&ex]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(fs::read_to_string(ex.join("other.txt")).unwrap(), "keep");
    for f in ["hello.wasm", "hello.js", "hello.d.ts", "package.json"] {
        assert!(ex.join(f).is_file(), "{f}");
    }
    // building again replaces the module
    assert!(build(&[&ex]).status.success());
    // a missing parent is created
    let deep = t.path.join("a/b/c");
    let o = build(&[&deep]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(deep.join("hello.wasm").is_file());
    // a file where the directory should be
    put(&t.path, "afile", "x");
    let o = build(&[&t.path.join("afile")]);
    assert!(!o.status.success());
    assert!(text(&o).contains("exists and is a file, not a directory"), "{}", text(&o));
    assert_eq!(fs::read_to_string(t.path.join("afile")).unwrap(), "x");
    // a file in the middle of the path: nothing is created
    let o = build(&[&t.path.join("afile/sub/deeper")]);
    assert!(!o.status.success());
    assert!(text(&o).contains("is a file, not a directory"), "{}", text(&o));
    assert!(!text(&o).contains("panicked"));
    // spaces and non-ASCII characters in the directory and in the file name; the module still runs
    let odd = t.path.join("my out/ünï ç");
    let o = build(&[&odd]);
    assert!(o.status.success(), "{}", text(&o));
    let r = Command::new("node").arg(odd.join("hello.js")).output().unwrap();
    assert_eq!(out(&r), "Hello, Mountain!\n", "{}", text(&r));
    put(&t.path, "mein Prüfstück.mtn", HELLO);
    let o = mtnc().arg("build").arg(t.path.join("mein Prüfstück.mtn")).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let js = t.path.join("mein Prüfstück-wasm/mein Prüfstück.js");
    assert!(js.is_file());
    let r = Command::new("node").arg(&js).output().unwrap();
    assert_eq!(out(&r), "Hello, Mountain!\n", "{}", text(&r));
    // a compile error leaves no output directory, also not for a missing parent
    put(&t.path, "bad.mtn", "fn main() { let x: i32 = \"s\"; }\n");
    let nope = t.path.join("x/y/z");
    let o = mtnc().arg("build").arg(t.path.join("bad.mtn")).args(["--target", "wasm", "-o"]).arg(&nope).output().unwrap();
    assert!(!o.status.success());
    assert!(!t.path.join("x").exists(), "a failed build created directories");
    assert!(!t.path.join("bad-wasm").exists());
}

// ---------------------------------------------------------------------------------------------------------------
// 3. missing tools
// ---------------------------------------------------------------------------------------------------------------

/// the full path of the first of `names` found on the real PATH
fn which(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for n in names {
        for d in std::env::split_paths(&path) {
            let p = d.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// a directory that holds symlinks to the named tools only; used as the whole `PATH` of the child process
fn fake_path(root: &Path, keep: &[&str]) -> PathBuf {
    let d = root.join("fakebin");
    fs::create_dir_all(&d).unwrap();
    for k in keep {
        let (link, names): (&str, &[&str]) = match *k {
            "clang" => ("clang-18", &["clang-18", "clang"]),
            "wasm-ld" => ("wasm-ld-18", &["wasm-ld-18", "wasm-ld"]),
            "node" => ("node", &["node"]),
            _ => panic!("unknown tool"),
        };
        let real = which(names).unwrap_or_else(|| panic!("{k} not installed"));
        let _ = std::os::unix::fs::symlink(real, d.join(link));
    }
    d
}

#[test]
fn a_missing_tool_is_named_with_the_way_to_install_it_and_leaves_nothing_behind() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8tool");
    put(&t.path, "hello.mtn", HELLO);
    let hello = t.path.join("hello.mtn");
    let cases: [(&[&str], &str, &str); 3] = [
        (&["wasm-ld", "node"], "`clang`", "apt install clang-18 lld-18"),
        (&["clang", "node"], "`wasm-ld`", "apt install clang-18 lld-18"),
        (&["clang", "wasm-ld"], "node", "https://nodejs.org"),
    ];
    // the control: all three tools on the fake PATH work
    let all = fake_path(&t.path, &["clang", "wasm-ld", "node"]);
    let o = mtnc().arg("run").arg(&hello).args(["--target", "wasm"]).env("PATH", &all).output().unwrap();
    assert_eq!(out(&o), "Hello, Mountain!\n", "control: {}", text(&o));
    let _ = fs::remove_dir_all(&all);
    for (keep, needle, how) in cases {
        let _ = fs::remove_dir_all(t.path.join("fakebin"));
        let path = fake_path(&t.path, keep);
        let outdir = t.path.join("o");
        let is_node = needle == "node";
        // `run` needs all three
        let o = mtnc().arg("run").arg(&hello).args(["--target", "wasm"]).env("PATH", &path).output().unwrap();
        let all = text(&o);
        assert!(!o.status.success(), "{needle}: {all}");
        assert!(all.contains(needle) && all.contains(how), "{needle}: {all}");
        assert!(!all.contains("panicked") && !all.contains("RUST_BACKTRACE"), "{all}");
        // `build` needs no `node`, but clang and wasm-ld
        let o = mtnc().arg("build").arg(&hello).args(["--target", "wasm", "-o"]).arg(&outdir).env("PATH", &path).output().unwrap();
        let all = text(&o);
        if is_node {
            assert!(o.status.success(), "build must not need node: {all}");
            assert!(outdir.join("hello.wasm").is_file());
            let _ = fs::remove_dir_all(&outdir);
        } else {
            assert!(!o.status.success(), "{needle}: {all}");
            assert!(all.contains(needle) && all.contains(how), "{needle}: {all}");
            assert!(!all.contains("panicked") && !all.contains("RUST_BACKTRACE"), "{all}");
            assert!(!outdir.exists(), "{needle}: a failed build left the output directory");
        }
        assert!(!t.path.join("hello-wasm").exists());
        // `check` and `--emit-ir` need no tool at all
        for extra in [&["check"][..], &["build", "--emit-ir"][..]] {
            let o = mtnc().args(extra).arg(&hello).args(["--target", "wasm"]).env("PATH", &path).output().unwrap();
            assert!(o.status.success(), "{extra:?}: {}", text(&o));
        }
    }
    // and with no tool at all
    let o = mtnc().arg("build").arg(&hello).args(["--target", "wasm", "-o"]).arg(t.path.join("o2")).env("PATH", "").output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("`clang`") && !t.path.join("o2").exists(), "{}", text(&o));
}

// ---------------------------------------------------------------------------------------------------------------
// 5. README recipe and examples/wasm
// ---------------------------------------------------------------------------------------------------------------

/// every fenced block of README.md whose info string has `<mark>=<value>` (or just `<mark>`): (value, contents)
fn readme_blocks(mark: &str) -> Vec<(String, String)> {
    let t = fs::read_to_string(manifest_dir().parent().unwrap().join("README.md")).unwrap();
    let key = format!("{mark}=");
    let mut out = Vec::new();
    let mut cur: Option<(String, String)> = None;
    for line in t.lines() {
        if let Some(c) = cur.as_mut() {
            if line.starts_with("```") {
                out.push(cur.take().unwrap());
            } else {
                c.1.push_str(line);
                c.1.push('\n');
            }
        } else if line.starts_with("```") {
            if let Some(v) = line.split_whitespace().find_map(|w| if w == mark { Some(String::new()) } else { w.strip_prefix(key.as_str()).map(|x| x.to_string()) }) {
                cur = Some((v, String::new()));
            }
        }
    }
    out
}

#[test]
fn the_readme_webassembly_recipe_works_exactly_as_written() {
    if !wasm_ready() {
        return;
    }
    let d = common::TempDir::new("m8readme");
    let files = readme_blocks("wasm-file");
    assert_eq!(files.len(), 3, "expected 3 `wasm-file=` blocks in the README");
    for (p, c) in &files {
        put(&d.path, p, c);
    }
    let runs = readme_blocks("wasm-run");
    let expect = readme_blocks("wasm-expect");
    assert_eq!((runs.len(), expect.len()), (1, 1));
    let mut actual = String::new();
    for line in runs[0].1.lines().filter(|l| !l.trim().is_empty()) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let mut c = if words[0] == "mtnc" { mtnc() } else { Command::new(words[0]) };
        c.args(&words[1..]).current_dir(&d.path);
        let o = c.output().unwrap();
        assert!(o.status.success(), "`{line}` failed:\n{}", text(&o));
        actual.push_str(&out(&o));
    }
    assert_eq!(actual, expect[0].1, "the output of the README recipe differs from its `wasm-expect` block");
    // the README names the files that the build wrote
    for f in ["tally.wasm", "tally.js", "tally.d.ts", "package.json"] {
        assert!(d.path.join("tally/web").join(f).is_file(), "{f}");
    }
}

/// builds the package `examples/wasm/<name>` into a fresh directory and returns it
fn build_example(t: &common::TempDir, name: &str, release: bool) -> PathBuf {
    let src = manifest_dir().join("examples/wasm").join(name);
    let work = t.path.join(name);
    copy_tree(&src, &work);
    let outd = t.path.join(format!("out_{name}"));
    let mut c = mtnc();
    c.arg("build").arg(&work).args(["--target", "wasm", "-o"]).arg(&outd);
    if release {
        c.arg("--release");
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{name}: {}", text(&o));
    assert!(!work.join("target").exists(), "{name}: `-o` must not also write target/");
    outd
}

fn node_script(dir: &Path, script: &str) -> Output {
    let f = dir.join("client.mjs");
    fs::write(&f, script).unwrap();
    Command::new("node").arg(&f).output().unwrap()
}

#[test]
fn example_calc_exports_work_in_node_in_debug_and_release() {
    if !wasm_ready() {
        return;
    }
    for release in [false, true] {
        let t = common::TempDir::new("m8calc");
        let o = build_example(&t, "calc", release);
        let r = node_script(
            &t.path,
            &format!(
                r#"import {{ instantiate, MountainError }} from "file://{}/calc.js";
const c = await instantiate();
console.log(c.add(2, 3), c.mul(6, 7), c.factorial(10), c.average([1, 2, 3, 4], 4), c.parity(7), c.parity(10));
console.log(c.divide(9, 3));
try {{ c.divide(1, 0); }} catch (e) {{ console.log(e instanceof MountainError, e.error); }}
console.log(c.liveBytes());
console.log(await c.run());
"#,
                o.display()
            ),
        );
        assert!(r.status.success(), "{}", text(&r));
        assert_eq!(out(&r), "5 42 3628800n 2.5 odd even\n3\ntrue division by zero\n0\ncalc is ready\n0\n", "release={release}");
        // the TypeScript file declares every export
        let d = fs::read_to_string(o.join("calc.d.ts")).unwrap();
        for f in ["add(a: number, b: number): number", "divide(a: number, b: number): number", "factorial(n: number): bigint", "parity(n: number): string"] {
            assert!(d.contains(f), "calc.d.ts lacks `{f}`:\n{d}");
        }
    }
}

#[test]
fn example_host_imports_call_the_host_and_name_a_missing_import() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8host");
    let o = build_example(&t, "host_imports", false);
    let url = format!("file://{}/host_imports.js", o.display());
    let r = node_script(
        &t.path,
        &format!(
            r#"import {{ instantiate }} from "{url}";
const lines = [];
const host = await instantiate({{
  js: {{ double_it: (x) => x * 2, pick: (label) => label === "lucky" ? 7 : 0 }},
  console: {{ log: (m) => lines.push("host log: " + m) }},
}});
console.log(host.run_all(10), lines.join("|"));
"#
        ),
    );
    assert!(r.status.success(), "{}", text(&r));
    // 20 (double) + 5 (hypot 3,4) + 7 (picked)
    assert_eq!(out(&r), "32 host log: run_all called\n", "{}", text(&r));
    // item 8 of the manager's list: the exact error of a missing import (the text goes to the doc round)
    let r = node_script(&t.path, &format!("import {{ instantiate }} from \"{url}\";\ntry {{ await instantiate({{}}); console.log(\"no error\"); }} catch (e) {{ console.log(e.constructor.name + \": \" + e.message); }}\n"));
    assert!(r.status.success(), "{}", text(&r));
    assert_eq!(
        out(&r),
        "Error: the Mountain program imports `double_it` (\"js\") but no function of that name was found in imports.js or globalThis\n",
        "{}",
        text(&r)
    );
}

#[test]
fn example_browser_page_works_with_the_built_calc_module() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8browser");
    let o = build_example(&t, "calc", false);
    // the page is used as the example says: the module is built next to it
    let html = fs::read_to_string(manifest_dir().join("examples/wasm/browser/index.html")).unwrap();
    assert!(html.contains("mtnc build examples/wasm/calc --target wasm -o examples/wasm/browser"), "the page's instructions changed");
    let site = t.path.join("site");
    fs::create_dir_all(&site).unwrap();
    for f in ["calc.wasm", "calc.js", "calc.d.ts", "package.json"] {
        fs::copy(o.join(f), site.join(f)).unwrap();
    }
    // the `<script type="module">` of the page is run in Node with a minimal `document`
    let start = html.find("<script type=\"module\">").unwrap() + "<script type=\"module\">".len();
    let end = html.rfind("</script>").unwrap();
    let script = &html[start..end];
    let harness = format!(
        r#"const els = {{}};
const handlers = {{}};
globalThis.document = {{ getElementById: (id) => (els[id] ??= {{ value: id === "a" ? "6" : "7", textContent: "", addEventListener: (ev, f) => {{ handlers[id + ":" + ev] = f; }} }}) }};
{script}
console.log(els.result.textContent);
handlers["go:click"]();
console.log(els.result.textContent);
"#
    );
    fs::write(site.join("page.mjs"), harness).unwrap();
    let r = Command::new("node").arg(site.join("page.mjs")).output().unwrap();
    assert!(r.status.success(), "{}", text(&r));
    assert_eq!(out(&r), "ready: 2 + 3 = 5\n6 × 7 = 42 (even)\n", "{}", text(&r));
}

// ---------------------------------------------------------------------------------------------------------------
// 6. gate audit and robustness probes
// ---------------------------------------------------------------------------------------------------------------

fn rust_and_c_sources() -> Vec<(String, String)> {
    let mut v = Vec::new();
    for sub in ["src", "src/codegen", "runtime"] {
        for e in fs::read_dir(manifest_dir().join(sub)).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() && matches!(p.extension().and_then(|x| x.to_str()), Some("rs") | Some("c") | Some("h")) {
                v.push((p.display().to_string(), fs::read_to_string(&p).unwrap()));
            }
        }
    }
    v
}

#[test]
fn no_phase_15_gate_message_is_left_anywhere() {
    // a user-visible text (a string literal) must not speak of milestones, of "Phase 15" or of the old wasm gates;
    // comments are fine. The only wasm-only refusals are the ones Document 21 lists.
    let mut bad = Vec::new();
    for (name, src) in rust_and_c_sources() {
        for (n, line) in src.lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("//") || t.starts_with('*') || t.starts_with("/*") {
                continue;
            }
            let code = line.split("//").next().unwrap_or("");
            if code.contains("mtnc 1.0.0-dev (Phase 15") {
                continue; // the version banner names the phase on purpose (it is not a gate)
            }
            if !code.contains('"') {
                continue;
            }
            for needle in ["milestone", "Milestone", "Phase 15", "NEEDS_M", "not supported on wasm", "not yet available on wasm", "wasm gate"] {
                if code.contains(needle) {
                    bad.push(format!("{name}:{}: {}", n + 1, line.trim()));
                }
            }
        }
    }
    assert!(bad.is_empty(), "gate-like messages remain:\n{}", bad.join("\n"));
    // the CLI help has no gate either
    let o = mtnc().arg("--help").output().unwrap();
    let h = text(&o);
    assert!(!h.contains("milestone") && !h.contains("Phase 15"), "{h}");
}

/// one program that uses every feature the wasm target gained in Phase 15; it must compile for wasm
const EVERYTHING: &str = r#"pub struct P { pub x: i32, pub y: f64 }
pub enum E { A, B(i32), C(String) }
export fn f_plain(a: i32) -> i32 { return a; }
export fn f_struct(p: P) -> P { return p; }
export fn f_enum(e: E) -> E { return e; }
export fn f_opt(o: Option<i32>) -> Option<i32> { return o; }
export fn f_res(x: i32) -> Result<i32, String> { if x < 0 { return Err(String::from("neg")); } return Ok(x); }
export fn f_str(s: String) -> String { return s; }
export fn f_arr(a: [i32]) -> [i32] { return a; }
export fn f_128(a: i128) -> i128 { return a; }
export async fn f_async(a: i32) -> i32 { await sleepMs(1); return a; }
#target(wasm) {
    import "js:console" fn log(m: String);
    import "js" fn cb(f: fn(i32) -> i32) -> i32;
    import "js" async fn later(a: i32) -> i32;
}
fn gen() -> Generator<i32> { yield 1; yield 2; }
async fn task_body(a: i32) -> i32 { return a * 2; }
fn main() {
    let (tx, rx) = channel::<i32>(2);
    let h = spawn move { tx.send(5); };
    let _ = h;
    let m = Mutex::new(1);
    let _ = m;
}
"#;

#[test]
fn every_phase_15_feature_compiles_for_wasm_and_the_gates_are_gone() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8all");
    put(&t.path, "all.mtn", EVERYTHING);
    let o = mtnc().arg("build").arg(t.path.join("all.mtn")).args(["--target", "wasm", "-o"]).arg(t.path.join("o")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    // the only refusals left are listed by the document: OS threads (and `dyn` at the boundary)
    put(&t.path, "os.mtn", "fn main() { let t = thread::spawnOS(move || 1); let _ = t.join(); }\n");
    let o = mtnc().arg("build").arg(t.path.join("os.mtn")).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success() && text(&o).contains("`thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)"), "{}", text(&o));
    assert!(!t.path.join("os-wasm").exists());
}

#[test]
fn a_package_of_200_modules_builds_for_wasm_and_equals_native() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8mods");
    put(&t.path, "big/mountain.toml", "[package]\nname = \"big\"\nversion = \"0.1.0\"\n");
    let mut main = String::new();
    for i in 0..200 {
        put(&t.path, &format!("big/m{i}.mtn"), &format!("pub struct S{i} {{ pub v: i64 }}\npub fn f{i}(x: i64) -> i64 {{ let s = S{i} {{ v: x + {i} }}; return s.v * 2; }}\n"));
        main.push_str(&format!("use m{i}::f{i};\n"));
    }
    main.push_str("fn main() {\n    let mut total: i64 = 0;\n");
    for i in 0..200 {
        main.push_str(&format!("    total = total + f{i}(1);\n"));
    }
    main.push_str("    println(total);\n}\n");
    put(&t.path, "big/main.mtn", &main);
    let dir = t.path.join("big");
    let start = std::time::Instant::now();
    let n = run_target(&dir, "native", &[]);
    assert!(n.status.success(), "{}", text(&n));
    let w = run_target(&dir, "wasm", &[]);
    assert!(w.status.success(), "{}", text(&w));
    // sum over i of (1 + i) * 2 = 2 * (200 + 199*200/2) = 40200
    assert_eq!(out(&n), "40200\n");
    assert_eq!(out(&w), "40200\n");
    eprintln!("200 modules, native + wasm run: {:?}", start.elapsed());
}

fn sha(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

#[test]
fn builds_are_deterministic_and_can_run_in_parallel() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8det");
    let prog = manifest_dir().join("examples/wasm/calc");
    for release in [false, true] {
        let mut dirs = Vec::new();
        for k in 0..2 {
            let d = t.path.join(format!("det_{release}_{k}"));
            // different working directories and output paths must not show in the result
            let cwd = t.path.join(format!("cwd{k}"));
            fs::create_dir_all(&cwd).unwrap();
            let mut c = mtnc();
            c.current_dir(&cwd).arg("build").arg(&prog).args(["--target", "wasm", "-o"]).arg(&d);
            if release {
                c.arg("--release");
            }
            let o = c.output().unwrap();
            assert!(o.status.success(), "{}", text(&o));
            dirs.push(d);
        }
        for f in ["calc.wasm", "calc.js", "calc.d.ts", "package.json"] {
            assert_eq!(sha(&dirs[0].join(f)), sha(&dirs[1].join(f)), "release={release}: {f} differs between two builds");
        }
    }
    // eight builds at once (four different programs, each twice) into eight directories
    let progs: Vec<PathBuf> = vec![prog.clone(), manifest_dir().join("examples/wasm/host_imports"), manifest_dir().join("examples/packages/bank"), manifest_dir().join("examples/hello.mtn")];
    let mut kids = Vec::new();
    for (i, p) in progs.iter().chain(progs.iter()).enumerate() {
        let d = t.path.join(format!("par{i}"));
        kids.push((i, d.clone(), mtnc().arg("build").arg(p).args(["--target", "wasm", "-o"]).arg(&d).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap()));
    }
    let mut results = Vec::new();
    for (i, d, k) in kids {
        let o = k.wait_with_output().unwrap();
        assert!(o.status.success(), "parallel build {i}: {}", String::from_utf8_lossy(&o.stderr));
        results.push((i, d));
    }
    for i in 0..4 {
        let (a, b) = (&results[i].1, &results[i + 4].1);
        let wasm_a: Vec<PathBuf> = fs::read_dir(a).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().map_or(false, |x| x == "wasm")).collect();
        assert_eq!(wasm_a.len(), 1);
        let name = wasm_a[0].file_name().unwrap();
        assert_eq!(sha(&wasm_a[0]), sha(&b.join(name)), "the two parallel builds of program {i} differ");
    }
    // the same output directory from several processes at once: every file stays whole and the module still loads
    let shared = t.path.join("shared");
    let kids: Vec<_> = (0..6).map(|_| mtnc().arg("build").arg(&prog).args(["--target", "wasm", "-o"]).arg(&shared).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap()).collect();
    for k in kids {
        let o = k.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    let mut names: Vec<String> = fs::read_dir(&shared).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
    names.sort();
    assert_eq!(names, ["calc.d.ts", "calc.js", "calc.wasm", "package.json"], "stray files after parallel builds");
    assert_eq!(sha(&shared.join("calc.wasm")), sha(&results[0].1.join("calc.wasm")));
}

// ---------------------------------------------------------------------------------------------------------------
// 6b. the error table: one row per wasm-specific diagnostic (compile time and JavaScript side), each with the exact
//     text the user sees. The table is also printed in WORKLOG_15.md.
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn error_table_compile_time() {
    let t = common::TempDir::new("m8err");
    let rows: &[(&str, &str)] = &[
        ("export fn g<T>(x: T) -> T { return x; } fn main() {}", "`export` functions cannot be generic: `g` has type parameters; export a concrete wrapper function instead (Document 21 §9.3)"),
        ("export fn g() -> Generator<i32> { yield 1; } fn main() {}", "`export` functions cannot be generators: `g` yields; export a function that collects the values instead (Document 21 §9.3)"),
        ("#target(wasm) { import \"js\" fn f<T>(x: T); } fn main() {}", "`import \"js\"` functions cannot be generic: `f` has type parameters (Document 21 §9.5a)"),
        ("export fn g(x: borrow i32) -> i32 { return *x; } fn main() {}", "references (`borrow`, `&`) cannot cross the boundary; pass the value itself (parameter `x` of `g`; Document 21 §9.12)"),
        ("export fn g(a: i32 = 3) -> i32 { return a; } fn main() {}", "`export` functions cannot have default parameter values: `a` of `g` (Document 21 §9.3)"),
        ("export fn g(x: &str) -> i32 { return 1; } fn main() {}", "references (`borrow`, `&`) cannot cross the boundary"),
        ("export fn g(x: *const i32) -> i32 { return 1; } fn main() {}", "raw pointers cannot cross the boundary (parameter `x` of `g`; Document 21 §9.12)"),
        ("export fn g(x: Rc<i32>) -> i32 { return 1; } fn main() {}", "`Rc` is a reference-counted pointer and has no JavaScript equivalent"),
        ("struct P { x: i32 } export fn g(p: P) -> i32 { return p.x; } fn main() {}", "exported type `P` has a private field `x`; make the struct and every field `pub`"),
        ("export fn dup() -> i32 { return 1; } mod m { export fn dup() -> i32 { return 2; } } fn main() {}", "the export name `dup` is used twice: first at 1:1, again here; export names are the plain item names and must be unique in the package, also across modules (Document 21 §9.3)"),
        ("export fn g(x: Option<Option<i32>>) -> i32 { return 1; } fn main() {}", "`Option<Option<T>>`: the JavaScript side cannot tell them apart"),
        ("export fn g(x: Result<i32, String>) -> i32 { return 1; } fn main() {}", "`Result` is only allowed as the return type of the function (a parameter or a field cannot be a `Result`)"),
        ("export fn g() -> Vec<i32> { return 1; } fn main() {}", "`Vec` needs `std::collections`, which arrives in Phase 16"),
        ("export fn g(x: Box<dyn Shape>) -> i32 { return 1; } trait Shape { fn a(self) -> i32; } fn main() {}", "function values of this kind arrive with Phase 16 (A2); use a `fn(A, …) -> R` value for a callback"),
        ("fn lib() -> i32 { return 1; }", "no `fn main()` and no `export fn` found: a wasm module needs an entry point or at least one `export` item"),
        ("fn main() { let t = thread::spawnOS(move || 1); }", "type error in `main`: `thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)"),
        ("async fn gen() -> Generator<i32> { yield 1; } fn main() {}", "`async` generators are not supported: `async fn gen` yields; use a generator function (`fn ... -> Generator<T>`) or an `async fn` that returns one value (Document 21 §9.13 item 6, Document 12 §11.4)"),
        ("import \"js\" fn f(x: i32); fn main() {}", "`import \"js\"` only exists for the wasm target: put it inside a `#target(wasm)` block (Document 21 §9.5a)"),
    ];
    for (i, (src, want)) in rows.iter().enumerate() {
        let f = t.path.join(format!("e{i}.mtn"));
        fs::write(&f, src).unwrap();
        let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "-o"]).arg(t.path.join(format!("o{i}"))).output().unwrap();
        let all = text(&o);
        assert!(!o.status.success(), "row {i} should fail: {src}\n{all}");
        assert!(all.contains(want), "row {i}: expected\n  {want}\nin\n{all}");
        assert!(all.contains("mtnc build: aborting, no module produced"), "row {i}: {all}");
        assert!(!all.contains("panicked") && !all.contains("RUST_BACKTRACE"), "row {i}: {all}");
        assert!(!t.path.join(format!("o{i}")).exists(), "row {i}: output directory left behind");
    }
}

#[test]
fn error_table_javascript_side() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8jserr");
    put(
        &t.path,
        "rt.mtn",
        "export fn add(a: i32, b: i32) -> i32 { return a + b; }\nexport fn big(a: u64) -> u64 { return a; }\nexport fn text(s: String) -> String { return s; }\nexport fn arr(a: [i32]) -> i32 { return a[0]; }\nexport fn boom(a: i32) -> i32 { let v = [1, 2, 3]; return v[a as usize]; }\nexport fn die() { panic(\"custom panic\"); }\nfn main() {}\n",
    );
    let o = mtnc().arg("build").arg(t.path.join("rt.mtn")).args(["--target", "wasm", "-o"]).arg(t.path.join("o")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let r = node_script(
        &t.path,
        &format!(
            r#"import {{ instantiate }} from "file://{}/rt.js";
const show = async (label, f) => {{ try {{ console.log(label, "=>", await f()); }} catch (e) {{ console.log(label, "!!", e.constructor.name + ": " + e.message.split("\n")[0], e.code ?? ""); }} }};
let i = await instantiate({{ stderr: () => {{}} }});
await show("add str", () => i.add("x", 1));
await show("add float", () => i.add(1.5, 1));
await show("add range", () => i.add(2 ** 40, 1));
await show("add missing", () => i.add(1));
await show("big number", () => i.big(5));
await show("big neg", () => i.big(-1n));
await show("text num", () => i.text(5));
await show("arr notarray", () => i.arr("a"));
await show("arr empty", () => i.arr([]));
i = await instantiate({{ stderr: () => {{}} }});
await show("die", () => i.die());
await show("after die", () => i.add(1, 2));
i = await instantiate({{ stderr: () => {{}} }});
await show("boom", () => i.boom(7));
"#,
            t.path.join("o").display()
        ),
    );
    assert!(r.status.success(), "{}", text(&r));
    let expected = "add str !! TypeError: add: argument a must be an integer number, got string \n\
add float !! TypeError: add: argument a must be an integer number, got number 1.5 \n\
add range !! RangeError: add: argument a must be between -2147483648 and 2147483647, got 1099511627776 \n\
add missing !! TypeError: add: argument b must be an integer number, got undefined \n\
big number !! TypeError: big: argument a must be a bigint, got number \n\
big neg !! RangeError: big: argument a must be between 0 and 18446744073709551615, got -1 \n\
text num !! TypeError: text: argument s must be a string, got number \n\
arr notarray !! TypeError: arr: argument a must be a Int32Array or an Array, got string \n\
arr empty !! MountainPanic: thread 'main' panicked: index out of bounds: the length is 0 but the index is 0 101\n\
die !! MountainPanic: thread 'main' panicked: custom panic 101\n\
after die !! Error: this Mountain instance is unusable after a panic or trap (thread 'main' panicked: custom panic); call instantiate() again to get a fresh one \n\
boom !! MountainPanic: thread 'main' panicked: index out of bounds: the length is 3 but the index is 7 101\n";
    assert_eq!(out(&r), expected);
}

// ---------------------------------------------------------------------------------------------------------------
// 7. the allocator (register 176): free runs are found and merged without walking every run
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn twenty_thousand_holes_then_twenty_thousand_larger_allocations_take_under_a_second() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8alloc");
    put(&t.path, "a.mtn", HELLO);
    // a debug build (no `--release`): the limit is about the algorithm, not about optimisation
    let o = mtnc().arg("build").arg(t.path.join("a.mtn")).args(["--target", "wasm", "-o"]).arg(t.path.join("o")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let r = node_script(
        &t.path,
        &format!(
            r#"import {{ instantiate }} from "file://{}/a.js";
const m = await instantiate();
const x = m.instance ? m.instance.exports : null;
"#,
            t.path.join("o").display()
        ),
    );
    // the instance does not hand out its raw exports: use the module directly, as the glue does
    let _ = r;
    let wasm = t.path.join("o/a.wasm");
    let script = format!(
        r#"import fs from "node:fs";
const bytes = fs.readFileSync("{}");
const mem = {{ buf: null }};
const imports = {{ mtn_host: {{ write() {{}}, exit(c) {{ throw new Error("exit " + c); }}, nowMs: () => 0, fmtF64: () => 0 }} }};
const {{ instance }} = await WebAssembly.instantiate(bytes, imports);
const e = instance.exports;
const N = 20000;
const live0 = e.__mtn_live_bytes();
// 1. 40,000 blocks of 4 KiB, every second one freed: 20,000 holes of one page between live blocks
const blocks = [];
for (let i = 0; i < 2 * N; i++) blocks.push(e.__mtn_alloc(4096, 4096));
for (let i = 0; i < 2 * N; i += 2) e.__mtn_dealloc(blocks[i], 4096, 4096);
// 2. 20,000 allocations of 8 KiB: none of them fits a hole
const t0 = performance.now();
const big = [];
for (let i = 0; i < N; i++) big.push(e.__mtn_alloc(8192, 4096));
const ms = performance.now() - t0;
console.log("holes_ms " + ms.toFixed(0));
// no two live blocks overlap and nothing lies inside a live 4 KiB block
const live = [];
for (let i = 1; i < 2 * N; i += 2) live.push([blocks[i], 4096]);
for (const b of big) live.push([b, 8192]);
live.sort((a, b) => a[0] - b[0]);
for (let i = 1; i < live.length; i++) if (live[i - 1][0] + live[i - 1][1] > live[i][0]) throw new Error("overlap at " + live[i][0]);
// 3. free everything (in a scrambled order): the memory must coalesce into one run again
for (const b of big) e.__mtn_dealloc(b, 8192, 4096);
const rest = [];
for (let i = 1; i < 2 * N; i += 2) rest.push(blocks[i]);
for (let i = rest.length - 1; i >= 0; i -= 2) e.__mtn_dealloc(rest[i], 4096, 4096);
for (let i = rest.length - 2; i >= 0; i -= 2) e.__mtn_dealloc(rest[i], 4096, 4096);
console.log("live " + (e.__mtn_live_bytes() - live0));
const size = instance.exports.memory.buffer.byteLength;
const want = size - 11534336; // the 10 MiB stack, the data and the first pages stay out (as in the M2 test)
const p = e.__mtn_alloc(want, 16); // nearly the whole memory in one piece, without growing
console.log("whole " + (instance.exports.memory.buffer.byteLength === size));
e.__mtn_dealloc(p, want, 16);
console.log("live " + (e.__mtn_live_bytes() - live0));
"#,
        wasm.display()
    );
    let r = node_script(&t.path, &script);
    assert!(r.status.success(), "{}", text(&r));
    let o = out(&r);
    let ms: f64 = o.lines().find_map(|l| l.strip_prefix("holes_ms ")).unwrap().trim().parse().unwrap();
    eprintln!("20,000 holes, then 20,000 allocations of 8 KiB: {ms} ms");
    assert!(ms < 1000.0, "20,000 holes took {ms} ms (limit 1000 ms)\n{o}");
    assert!(o.contains("live 0\nwhole true\nlive 0\n"), "{o}");
}

#[test]
fn allocator_random_workload_keeps_blocks_apart_aligned_and_coalesces() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m8allocr");
    put(&t.path, "a.mtn", HELLO);
    let o = mtnc().arg("build").arg(t.path.join("a.mtn")).args(["--target", "wasm", "-o"]).arg(t.path.join("o")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let script = format!(
        r#"import fs from "node:fs";
const bytes = fs.readFileSync("{}");
const imports = {{ mtn_host: {{ write() {{}}, exit(c) {{ throw new Error("exit " + c); }}, nowMs: () => 0, fmtF64: () => 0 }} }};
const {{ instance }} = await WebAssembly.instantiate(bytes, imports);
const e = instance.exports;
let seed = 12345;
const rnd = (n) => {{ seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }};
const sizes = [1, 8, 16, 100, 2048, 2049, 4096, 5000, 16384, 20000, 65536, 100000, 300000];
const aligns = [1, 16, 4096, 16384, 65536];
const live = new Map(); // ptr -> [size, align]
const base = e.__mtn_live_bytes();
const check = () => {{
  const iv = [...live.entries()].map(([p, [s]]) => [p, p + Math.max(s, 1)]).sort((a, b) => a[0] - b[0]);
  for (let i = 1; i < iv.length; i++) if (iv[i - 1][1] > iv[i][0]) throw new Error("overlap " + iv[i - 1] + " " + iv[i]);
}};
for (let step = 0; step < 6000; step++) {{
  if (live.size < 400 && rnd(100) < 60) {{
    const s = sizes[rnd(sizes.length)], a = aligns[rnd(aligns.length)];
    const p = e.__mtn_alloc(s, a);
    if (p % Math.max(a, 16) !== 0) throw new Error("misaligned " + p + " " + a);
    live.set(p, [s, a]);
  }} else if (live.size > 0) {{
    const keys = [...live.keys()];
    const p = keys[rnd(keys.length)];
    const [s, a] = live.get(p);
    e.__mtn_dealloc(p, s, a);
    live.delete(p);
  }}
  if (step % 500 === 0) check();
}}
check();
for (const [p, [s, a]] of live) e.__mtn_dealloc(p, s, a);
console.log("live " + (e.__mtn_live_bytes() - base));
const size = instance.exports.memory.buffer.byteLength;
const p = e.__mtn_alloc(size - 11534336, 16);
console.log("whole " + (instance.exports.memory.buffer.byteLength === size));
"#,
        t.path.join("o/a.wasm").display()
    );
    let r = node_script(&t.path, &script);
    assert!(r.status.success(), "{}", text(&r));
    assert_eq!(out(&r), "live 0\nwhole true\n", "{}", text(&r));
}
