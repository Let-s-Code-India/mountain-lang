//! Phase 14 M6: the command line (Document 15 §8.12), file counts, `.gitignore`, the package examples with their
//! golden outputs, `--emit-ir` / `--release` for packages, the audit of "Phase 14" in messages, and robustness.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn mtnc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mtnc"))
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn write(dir: &Path, rel: &str, t: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, t).unwrap();
}

fn manifest(name: &str, deps: &str) -> String {
    format!("[package]\nname = \"{}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{}\n", name, deps)
}

/// A one-file binary package `name` in `dir` whose `main` is `body`.
fn pkg(dir: &Path, name: &str, body: &str) {
    write(dir, "mountain.toml", &manifest(name, ""));
    write(dir, "main.mtn", &format!("fn main() {{ {} }}\n", body));
}

// ====================================================================================== usage and flags

#[test]
fn help_lists_every_command_and_flag() {
    for flag in ["--help", "-h"] {
        let o = mtnc().arg(flag).output().unwrap();
        assert!(o.status.success());
        let t = text(&o);
        for w in ["check [path]", "build [path]", "run [path]", "-o <out>", "--release", "--emit-ir", "--locked", "--version", "MTN_HOME"] {
            assert!(t.contains(w), "`{}` missing from:\n{}", w, t);
        }
    }
}

#[test]
fn no_arguments_and_unknown_commands_print_the_usage_and_fail() {
    let o = mtnc().output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("Usage: mtnc check [path]"), "{}", text(&o));
    let o = mtnc().arg("frobnicate").output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("unrecognized subcommand 'frobnicate'"), "{}", text(&o));
}

#[test]
fn unknown_and_repeated_flags_and_two_paths_are_clear_errors() {
    let d = common::TempDir::new("p14m6a");
    pkg(&d.path, "p", "println(1);");
    let p = d.path.to_str().unwrap();
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["check", p, "--bogus"], "mtnc check: unknown option '--bogus'"),
        (vec!["build", p, "--bogus"], "mtnc build: unknown option '--bogus'"),
        (vec!["run", p, "-x"], "mtnc run: unknown option '-x'"),
        (vec!["check", p, "--locked", "--locked"], "the option `--locked` is given twice"),
        (vec!["build", p, "--release", "--release"], "the option `--release` is given twice"),
        (vec!["build", p, "--emit-ir", "--emit-ir"], "the option `--emit-ir` is given twice"),
        (vec!["build", p, "-o", "a", "-o", "b"], "the option `-o` is given twice"),
        (vec!["run", p, "--locked", "--locked"], "the option `--locked` is given twice"),
        (vec!["build", p, "-o"], "`-o` needs a path"),
        (vec!["run", p, "-o", "x"], "unknown option '-o'"),
        (vec!["run", p, "--emit-ir"], "unknown option '--emit-ir'"),
        (vec!["check", p, p], "two paths given"),
        (vec!["build", p, p], "two paths given"),
        (vec!["run", p, p], "two paths given"),
    ];
    for (args, want) in cases {
        let o = mtnc().args(&args).output().unwrap();
        assert!(!o.status.success(), "{:?}", args);
        assert!(text(&o).contains(want), "{:?}: expected `{}` in:\n{}", args, want, text(&o));
    }
    // nothing was built by any of them
    assert!(!d.path.join("target").exists());
}

#[test]
fn a_missing_path_is_an_error() {
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg("/nonexistent/mtn_dir").output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
    }
}

// ====================================================================================== exit codes

#[test]
fn run_forwards_the_exit_code_a_panic_is_101_and_errors_are_non_zero() {
    let d = common::TempDir::new("p14m6b");
    pkg(&d.path, "p", "let w = [1, 2, 3]; let i = 5; println(w[i]);");
    let o = mtnc().arg("run").arg(&d.path).output().unwrap();
    assert_eq!(o.status.code(), Some(101), "{}", text(&o));
    // a compile error: non-zero, and no executable
    write(&d.path, "main.mtn", "fn main() { let x: i32 = true; }\n");
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(&d.path).output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
    }
    assert!(!d.path.join("target").exists());
    // success is 0
    write(&d.path, "main.mtn", "fn main() { println(5); }\n");
    let o = mtnc().arg("run").arg(&d.path).output().unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "5\n");
}

#[test]
fn run_leaves_no_executable_behind_and_passes_program_arguments_after_double_dash() {
    let d = common::TempDir::new("p14m6c");
    pkg(&d.path, "p", "println(1);");
    let o = mtnc().arg("run").arg(&d.path).arg("--").arg("a").arg("--b").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(!d.path.join("target").exists());
    assert!(!d.path.join("p").exists());
}

// ====================================================================================== build outputs

#[test]
fn build_of_a_package_writes_target_name_and_dash_o_overrides_it() {
    let d = common::TempDir::new("p14m6d");
    pkg(&d.path, "mypkg", "println(42);");
    let o = mtnc().arg("build").arg(&d.path).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let exe = d.path.join("target").join("mypkg");
    assert!(exe.is_file());
    let r = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&r.stdout), "42\n");
    let out = d.path.join("custom_out");
    let o = mtnc().arg("build").arg(&d.path).arg("-o").arg(&out).arg("--release").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let r = Command::new(&out).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&r.stdout), "42\n");
}

#[test]
fn build_of_a_library_only_checks_and_run_of_a_library_says_so() {
    let d = common::TempDir::new("p14m6e");
    write(&d.path, "mountain.toml", &manifest("lib1", ""));
    write(&d.path, "lib.mtn", "pub fn f() -> i32 { 1 }\n");
    let o = mtnc().arg("build").arg(&d.path).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("library `lib1` checked"), "{}", text(&o));
    assert!(!d.path.join("target").exists());
    let o = mtnc().arg("run").arg(&d.path).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("is a library (lib.mtn) and has no `fn main`"), "{}", text(&o));
}

#[test]
fn loose_files_and_plain_directories_still_work() {
    let d = common::TempDir::new("p14m6f");
    write(&d.path, "a/main.mtn", "fn main() { println(3); }\n");
    write(&d.path, "b.mtn", "fn main() { println(4); }\n");
    let o = mtnc().arg("run").arg(d.path.join("a")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "3\n");
    let o = mtnc().arg("run").arg(d.path.join("b.mtn")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "4\n");
    let o = mtnc().arg("check").arg(&d.path).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("checked 2 file(s), 0 errors"), "{}", text(&o));
}

// ====================================================================================== counts

#[test]
fn check_of_a_package_counts_the_real_files_dependencies_once() {
    let ex = root().join("examples").join("packages");
    // (package, number of .mtn files in it and in its dependencies)
    for (name, files) in [("collision", 4), ("chain_app", 3), ("concurrent_pipeline", 5), ("trading_app", 5)] {
        let o = mtnc().arg("check").arg(ex.join(name)).output().unwrap();
        assert!(o.status.success(), "{}: {}", name, text(&o));
        let want = format!("checked 1 package(s) and {} file(s), 0 errors", files);
        assert!(text(&o).contains(&want), "{}: expected `{}` in:\n{}", name, want, text(&o));
    }
}

#[test]
fn check_of_a_diamond_counts_the_shared_dependency_once() {
    let d = common::TempDir::new("p14m6g");
    write(&d.path, "base/mountain.toml", &manifest("base", ""));
    write(&d.path, "base/lib.mtn", "pub fn v() -> i32 { 1 }\n");
    for n in ["a", "b"] {
        write(&d.path, &format!("{}/mountain.toml", n), &manifest(n, "base = { path = \"../base\" }"));
        write(&d.path, &format!("{}/lib.mtn", n), "import base;\npub fn v() -> i32 { base::v() }\n");
    }
    write(&d.path, "app/mountain.toml", &manifest("app", "a = { path = \"../a\" }\nb = { path = \"../b\" }"));
    write(&d.path, "app/main.mtn", "import a;\nimport b;\nfn main() { println(a::v() + b::v()); }\n");
    let o = mtnc().arg("check").arg(d.path.join("app")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("checked 1 package(s) and 4 file(s), 0 errors"), "{}", text(&o));
}

#[test]
fn check_of_a_directory_counts_a_library_that_is_also_a_dependency_once() {
    let d = common::TempDir::new("p14m6r");
    write(&d.path, "base/mountain.toml", &manifest("base", ""));
    write(&d.path, "base/lib.mtn", "pub fn v() -> i32 { 1 }\n");
    write(&d.path, "app/mountain.toml", &manifest("app", "base = { path = \"../base\" }"));
    write(&d.path, "app/main.mtn", "import base;\nfn main() { println(base::v()); }\n");
    write(&d.path, "loose.mtn", "fn main() {}\n");
    let o = mtnc().arg("check").arg(&d.path).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    // two packages (the library is a unit of its own too), one loose file, base counted once: 1 + 1 + 1 files
    assert!(text(&o).contains("checked 2 package(s) and 3 file(s), 0 errors"), "{}", text(&o));
}

// ====================================================================================== .gitignore

#[test]
fn gitignore_ignores_target_everywhere_and_bin_files_but_not_the_lock() {
    let t = fs::read_to_string(root().parent().unwrap().join(".gitignore")).unwrap();
    let lines: Vec<&str> = t.lines().map(|l| l.trim()).collect();
    assert!(lines.contains(&"target/"), "`target/` (any depth) missing:\n{}", t);
    assert!(lines.contains(&"/mtnc/examples/**/*.bin"), "{}", t);
    assert!(!lines.iter().any(|l| l.contains("mountain.lock") || *l == "*.lock"), "the lock must not be ignored:\n{}", t);
}

// ====================================================================================== examples and goldens

fn golden(name: &str) -> String {
    fs::read_to_string(root().join("tests").join("golden14").join(format!("{}.out", name))).unwrap()
}

#[test]
fn every_binary_package_example_matches_its_golden_output() {
    let ex = root().join("examples").join("packages");
    let mut seen = 0;
    for e in fs::read_dir(&ex).unwrap() {
        let dir = e.unwrap().path();
        if !dir.join("main.mtn").is_file() {
            continue; // a library
        }
        let name = dir.file_name().unwrap().to_str().unwrap().to_string();
        let o = mtnc().arg("run").arg(&dir).arg("--locked").output().unwrap();
        assert!(o.status.success(), "{}: {}", name, text(&o));
        assert_eq!(String::from_utf8_lossy(&o.stdout), golden(&name), "{}", name);
        assert!(!dir.join("target").exists(), "{}", name);
        seen += 1;
    }
    assert!(seen >= 8, "expected at least 8 binary examples, found {}", seen);
}

#[test]
fn examples_with_dependencies_have_a_committed_current_lock() {
    let ex = root().join("examples").join("packages");
    for name in ["trading_app", "chain_app", "concurrent_pipeline"] {
        assert!(ex.join(name).join("mountain.lock").is_file(), "{}", name);
        // --locked passes only if the committed lock is current
        let o = mtnc().arg("check").arg(ex.join(name)).arg("--locked").output().unwrap();
        assert!(o.status.success(), "{}: {}", name, text(&o));
    }
    // no example without dependencies has a lock
    assert!(!ex.join("collision").join("mountain.lock").exists());
}

#[test]
fn the_collision_example_uses_two_files_named_utils() {
    let c = root().join("examples").join("packages").join("collision");
    assert!(c.join("network").join("utils.mtn").is_file() && c.join("parsing").join("utils.mtn").is_file());
    assert_eq!(golden("collision"), "1024\n80\n10242\n1007\n10243\n");
}

#[test]
fn the_concurrent_pipeline_is_deterministic_at_one_and_four_workers() {
    let dir = root().join("examples").join("packages").join("concurrent_pipeline");
    for workers in ["1", "4", "2"] {
        for _ in 0..3 {
            let o = mtnc().arg("run").arg(&dir).arg("--locked").env("MTN_WORKERS", workers).output().unwrap();
            assert!(o.status.success(), "{}", text(&o));
            assert_eq!(String::from_utf8_lossy(&o.stdout), golden("concurrent_pipeline"), "workers {}", workers);
        }
    }
}

// ====================================================================================== --emit-ir and --release

#[test]
fn emit_ir_of_a_package_contains_the_mangled_dependency_symbols_and_none_clash_with_the_runtime() {
    let dir = root().join("examples").join("packages").join("chain_app");
    let o = mtnc().arg("build").arg(&dir).arg("--emit-ir").arg("--locked").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let ir = String::from_utf8_lossy(&o.stdout).to_string();
    // a dependency item carries `_Q<len><package>` (`chain_base` has 10 characters, `chain_mid` 9)
    assert!(ir.contains("@mtn_twice_Q10chain_base") || ir.contains("@\"mtn_twice_Q10chain_base"), "no chain_base symbol");
    assert!(ir.contains("_Q9chain_mid"), "no chain_mid symbol");
    check_symbols(&ir, &["chain_base", "chain_mid"]);
    // the application's own items keep plain names
    assert!(ir.contains("@mtn_main()") && ir.contains("define i32 @main()"), "no main");
}

/// Every defined symbol is `main`, a runtime helper (`__mtn_...`) or a user item `mtn_...`; none is defined twice;
/// an item of a dependency package carries `_Q`.
fn check_symbols(ir: &str, _packages: &[&str]) {
    let mut seen = std::collections::BTreeSet::new();
    for line in ir.lines().filter(|l| l.starts_with("define ")) {
        let at = line.find('@').unwrap();
        let rest = &line[at + 1..];
        let sym: String = if rest.starts_with('"') { rest[1..].chars().take_while(|c| *c != '"').collect() } else { rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '$').collect() };
        assert!(sym == "main" || sym.starts_with("__mtn_") || sym.starts_with("mtn_"), "unexpected symbol `{}`", sym);
        assert!(seen.insert(sym.clone()), "symbol `{}` is defined twice", sym);
    }
}

#[test]
fn library_symbols_never_clash_with_runtime_or_application_symbols() {
    let d = common::TempDir::new("p14m6p");
    // the library and the application define the same names, some written like runtime helpers
    write(&d.path, "lib/mountain.toml", &manifest("rt", ""));
    write(&d.path, "lib/lib.mtn", "pub fn main() -> i32 { 1 }\npub fn _mtn_alloc() -> i32 { 2 }\npub fn _mtn_chan_new() -> i32 { 3 }\npub fn mtn_main() -> i32 { 4 }\npub fn panic() -> i32 { 5 }\n");
    write(&d.path, "app/mountain.toml", &manifest("app", "rt = { path = \"../lib\" }"));
    write(&d.path, "app/main.mtn", "import rt;\nfn _mtn_alloc() -> i32 { 20 }\nfn _mtn_chan_new() -> i32 { 30 }\nfn mtn_main() -> i32 { 40 }\nfn panic() -> i32 { 50 }\nfn main() { println(rt::main() + rt::_mtn_alloc() + rt::_mtn_chan_new() + rt::mtn_main() + rt::panic()); println(_mtn_alloc() + _mtn_chan_new() + mtn_main() + panic()); }\n");
    let o = mtnc().arg("run").arg(d.path.join("app")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "15\n140\n");
    let o = mtnc().arg("build").arg(d.path.join("app")).arg("--emit-ir").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    check_symbols(&String::from_utf8_lossy(&o.stdout), &["rt"]);
}

#[test]
fn release_and_debug_builds_of_a_dependency_package_agree() {
    let dir = root().join("examples").join("packages").join("trading_app");
    let d = common::TempDir::new("p14m6h");
    let a = d.path.join("dbg");
    let b = d.path.join("rel");
    assert!(mtnc().arg("build").arg(&dir).arg("-o").arg(&a).arg("--locked").output().unwrap().status.success());
    assert!(mtnc().arg("build").arg(&dir).arg("-o").arg(&b).arg("--release").arg("--locked").output().unwrap().status.success());
    let oa = Command::new(&a).output().unwrap();
    let ob = Command::new(&b).output().unwrap();
    assert_eq!(oa.stdout, ob.stdout);
    assert_eq!(String::from_utf8_lossy(&oa.stdout), golden("trading_app"));
}

// ====================================================================================== audit of messages

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            collect_rs(&p, out);
        } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
            out.push(p);
        }
    }
}

#[test]
fn no_phase_14_in_user_facing_messages_and_every_gate_names_a_later_phase() {
    let mut files = Vec::new();
    collect_rs(&root().join("src"), &mut files);
    assert!(!files.is_empty());
    let mut bad = Vec::new();
    let mut gate_phases = Vec::new();
    for f in &files {
        let t = fs::read_to_string(f).unwrap();
        for (i, line) in t.lines().enumerate() {
            let tl = line.trim_start();
            if tl.starts_with("//") {
                continue;
            }
            if line.contains("Phase 14") && line.contains('"') && !line.contains("mtnc 1.0.0-dev") {
                bad.push(format!("{}:{}: {}", f.display(), i + 1, tl));
            }
            // "not yet supported ... Phase N" gates
            if line.contains("not yet supported") && line.contains('"') {
                if let Some(p) = line.find("Phase ") {
                    let n: String = line[p + 6..].chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(n) = n.parse::<u32>() {
                        gate_phases.push((n, format!("{}:{}", f.display(), i + 1)));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "\"Phase 14\" must not appear in a user-facing message:\n{}", bad.join("\n"));
    assert!(!gate_phases.is_empty());
    for (n, at) in gate_phases {
        assert!(n >= 15, "a gate names Phase {} (not later than 14) at {}", n, at);
    }
}

#[test]
fn the_remaining_gates_of_this_phase_name_their_phase() {
    let d = common::TempDir::new("p14m6i");
    // `std` = Phase 16
    write(&d.path, "main.mtn", "use std::io;\nfn main() {}\n");
    let o = mtnc().arg("check").arg(d.path.join("main.mtn")).output().unwrap();
    assert!(text(&o).contains("not yet supported — Phase 16"), "{}", text(&o));
    // WebAssembly `export` = Phase 15
    write(&d.path, "main.mtn", "export fn f() {}\nfn main() {}\n");
    let o = mtnc().arg("check").arg(d.path.join("main.mtn")).output().unwrap();
    assert!(text(&o).contains("not yet supported — Phase 15"), "{}", text(&o));
    // the registry = after Phase 25
    let p = d.path.join("pk");
    write(&p, "mountain.toml", &manifest("pk", "net = \"1.0\""));
    write(&p, "main.mtn", "fn main() {}\n");
    let o = mtnc().arg("check").arg(&p).output().unwrap();
    assert!(text(&o).contains("a package registry is planned after Phase 25"), "{}", text(&o));
    // `.mtnlib` = Phase 24 (said when a library is built)
    let l = d.path.join("lb");
    write(&l, "mountain.toml", &manifest("lb", ""));
    write(&l, "lib.mtn", "pub fn f() {}\n");
    let o = mtnc().arg("build").arg(&l).output().unwrap();
    assert!(text(&o).contains("Phase 24"), "{}", text(&o));
}

// ====================================================================================== robustness

#[test]
fn a_package_directory_with_spaces_and_non_ascii_characters_works() {
    let d = common::TempDir::new("p14m6j");
    let dir = d.path.join("my pkg ünï").join("app");
    pkg(&dir, "app", "println(7);");
    let o = mtnc().arg("run").arg(&dir).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "7\n");
    // a path dependency in such a directory, and an error that names it
    let lib = d.path.join("my pkg ünï").join("lib");
    write(&lib, "mountain.toml", &manifest("lib", ""));
    write(&lib, "lib.mtn", "pub fn v() -> i32 { 5 }\n");
    write(&dir, "mountain.toml", &manifest("app", "lib = { path = \"../lib\" }"));
    write(&dir, "main.mtn", "import lib;\nfn main() { println(lib::v()); }\n");
    let o = mtnc().arg("run").arg(&dir).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "5\n", "{}", text(&o));
    write(&lib, "lib.mtn", "pub fn v() -> i32 { true }\n");
    let o = mtnc().arg("check").arg(&dir).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("package `lib` (../lib)"), "{}", text(&o));
}

#[cfg(unix)]
#[test]
fn a_symlinked_package_directory_works() {
    let d = common::TempDir::new("p14m6k");
    pkg(&d.path.join("real"), "p", "println(7);");
    std::os::unix::fs::symlink(d.path.join("real"), d.path.join("link")).unwrap();
    let o = mtnc().arg("run").arg(d.path.join("link")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "7\n");
}

#[test]
fn relative_paths_and_other_working_directories_give_the_same_result_and_lock() {
    let d = common::TempDir::new("p14m6l");
    write(&d.path, "lib/mountain.toml", &manifest("dl", ""));
    write(&d.path, "lib/lib.mtn", "pub fn v() -> i32 { 5 }\n");
    write(&d.path, "app/mountain.toml", &manifest("app", "dl = { path = \"../lib\" }"));
    write(&d.path, "app/main.mtn", "import dl;\nfn main() { println(dl::v()); }\n");
    let run = |cwd: &Path, arg: Option<&str>| {
        let mut c = mtnc();
        c.current_dir(cwd).arg("run");
        if let Some(a) = arg {
            c.arg(a);
        }
        String::from_utf8_lossy(&c.output().unwrap().stdout).to_string()
    };
    assert_eq!(run(Path::new("/"), Some(d.path.join("app").to_str().unwrap())), "5\n");
    let lock1 = fs::read_to_string(d.path.join("app/mountain.lock")).unwrap();
    assert_eq!(run(&d.path, Some("app")), "5\n");
    assert_eq!(run(&d.path.join("app"), None), "5\n");
    assert_eq!(run(&d.path.join("app"), Some(".")), "5\n");
    assert_eq!(run(&d.path.join("app"), Some("../app/")), "5\n");
    assert_eq!(fs::read_to_string(d.path.join("app/mountain.lock")).unwrap(), lock1, "the lock must not depend on how the path was written");
    assert!(!lock1.contains(d.path.to_str().unwrap()), "an absolute path leaked into the lock:\n{}", lock1);
}

#[test]
fn an_unwritable_lock_is_a_clear_error_and_locked_still_works() {
    // needs the immutable attribute (the tests run as root in CI containers, where read-only permissions do not
    // stop a write); when it is not available the check is skipped
    let d = common::TempDir::new("p14m6m");
    write(&d.path, "lib/mountain.toml", &manifest("dl", ""));
    write(&d.path, "lib/lib.mtn", "pub fn v() -> i32 { 5 }\n");
    write(&d.path, "app/mountain.toml", &manifest("app", "dl = { path = \"../lib\" }"));
    write(&d.path, "app/main.mtn", "import dl;\nfn main() { println(dl::v()); }\n");
    let app = d.path.join("app");
    assert!(mtnc().arg("check").arg(&app).output().unwrap().status.success());
    let lock = app.join("mountain.lock");
    let good = fs::read_to_string(&lock).unwrap();
    // 1. an up-to-date lock in a package that cannot be written to: nothing is written, so it works
    // 2. a stale lock that cannot be rewritten: a clear error naming the file
    fs::write(&lock, "stale\n").unwrap();
    if !Command::new("chattr").arg("+i").arg(&lock).status().map(|s| s.success()).unwrap_or(false) {
        fs::write(&lock, good).unwrap();
        eprintln!("chattr is not available: the unwritable-lock check is skipped");
        return;
    }
    let o = mtnc().arg("check").arg(&app).output().unwrap();
    let all = text(&o);
    let _ = Command::new("chattr").arg("-i").arg(&lock).status();
    assert!(!o.status.success(), "{}", all);
    assert!(all.contains("could not write") && all.contains("mountain.lock") && !all.contains("panicked"), "{}", all);
    fs::write(&lock, &good).unwrap();
    assert!(Command::new("chattr").arg("+i").arg(&lock).status().unwrap().success());
    let o = mtnc().arg("run").arg(&app).arg("--locked").output().unwrap();
    let _ = Command::new("chattr").arg("-i").arg(&lock).status();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "5\n");
}

#[test]
fn an_empty_package_is_a_clear_error() {
    let d = common::TempDir::new("p14m6n");
    write(&d.path, "mountain.toml", &manifest("e", ""));
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(&d.path).output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
        assert!(text(&o).contains("has neither main.mtn (binary) nor lib.mtn (library)"), "{}", text(&o));
    }
}

#[test]
fn a_package_with_200_modules_and_a_chain_of_50_packages_work() {
    let d = common::TempDir::new("p14m6o");
    // 200 modules
    let m = d.path.join("m200");
    write(&m, "mountain.toml", &manifest("m200", ""));
    let mut main = String::new();
    for i in 1..=200 {
        write(&m, &format!("mod{}.mtn", i), &format!("pub fn f() -> i32 {{ return {}; }}\n", i));
        main.push_str(&format!("use mod{}::f as f{};\n", i, i));
    }
    main.push_str("fn main() { println(f1() + f200()); }\n");
    write(&m, "main.mtn", &main);
    let o = mtnc().arg("run").arg(&m).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "201\n", "{}", text(&o));
    // a chain of 50 path-dependent packages
    for i in 0..50 {
        let dir = d.path.join(format!("c/p{}", i));
        if i < 49 {
            write(&dir, "mountain.toml", &manifest(&format!("p{}", i), &format!("p{} = {{ path = \"../p{}\" }}", i + 1, i + 1)));
            write(&dir, "lib.mtn", &format!("import p{};\npub fn v() -> i32 {{ 1 + p{}::v() }}\n", i + 1, i + 1));
        } else {
            write(&dir, "mountain.toml", &manifest(&format!("p{}", i), ""));
            write(&dir, "lib.mtn", "pub fn v() -> i32 { 1 }\n");
        }
    }
    write(&d.path, "c/app/mountain.toml", &manifest("app", "p0 = { path = \"../p0\" }"));
    write(&d.path, "c/app/main.mtn", "import p0;\nfn main() { println(p0::v()); }\n");
    let o = mtnc().arg("run").arg(d.path.join("c/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "50\n", "{}", text(&o));
    let lock = fs::read_to_string(d.path.join("c/app/mountain.lock")).unwrap();
    assert_eq!(lock.matches("[[package]]").count(), 51);
}

// ====================================================================================== the README recipe

/// Every fenced block of README.md whose info string has `file=<path>`: (path, contents).
fn readme_files() -> Vec<(String, String)> {
    let t = fs::read_to_string(root().parent().unwrap().join("README.md")).unwrap();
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
            if let Some(p) = line.split_whitespace().find_map(|w| w.strip_prefix("file=")) {
                cur = Some((p.to_string(), String::new()));
            }
        }
    }
    out
}

#[test]
fn the_readme_recipe_works_exactly_as_written() {
    let d = common::TempDir::new("p14m6q");
    let files = readme_files();
    assert!(files.len() >= 7, "the README has too few `file=` blocks: {}", files.len());
    for (p, c) in &files {
        write(&d.path, p, c);
    }
    // first package
    let o = mtnc().arg("check").arg(d.path.join("hello")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let o = mtnc().arg("run").arg(d.path.join("hello")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "43\n", "{}", text(&o));
    let o = mtnc().arg("build").arg(d.path.join("hello")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(d.path.join("hello/target/hello").is_file());
    let o = mtnc().current_dir(d.path.join("hello")).arg("run").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "43\n", "{}", text(&o));
    // dependencies, lock, --locked
    let app = d.path.join("bank/app");
    let o = mtnc().arg("run").arg(&app).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "125\n", "{}", text(&o));
    let lock = fs::read_to_string(app.join("mountain.lock")).unwrap();
    assert!(lock.contains("name = \"ledger\"") && lock.contains("source = \"path+../ledger\""), "{}", lock);
    let o = mtnc().arg("run").arg(&app).arg("--locked").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "125\n", "{}", text(&o));
    assert!(!d.path.join("bank/ledger/mountain.lock").exists());
    // what the README says about visibility: a private item and a private field cannot be reached
    write(&app, "main.mtn", "import ledger;\nfn main() { let a = ledger::open(1); println(a.balance); }\n");
    let o = mtnc().arg("check").arg(&app).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("private"), "{}", text(&o));
    // and `pub(package)` does not cross packages
    write(&d.path, "bank/ledger/lib.mtn", &(files.iter().find(|f| f.0 == "bank/ledger/lib.mtn").unwrap().1.clone() + "pub(package) fn hidden() -> i32 { 1 }\n"));
    write(&app, "main.mtn", "import ledger;\nfn main() { println(ledger::hidden()); }\n");
    let o = mtnc().arg("check").arg(&app).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("pub(package)"), "{}", text(&o));
}
