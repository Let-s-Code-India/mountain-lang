//! `mtnc` CLI entry point (Document 17 §8).
//!
//! * `mtnc check [path]` — full front end (lexer, parser, name resolution, type checker incl.
//!   exhaustiveness, borrow checker); prints every diagnostic; non-zero exit if anything has an error.
//!   `path` (default `.`) is a package directory (has `mountain.toml`), a loose `.mtn` file, or any other
//!   directory (walked: packages below are checked as packages, other `.mtn` files one by one).
//! * `mtnc build [path] [-o out] [--release] [--emit-ir]` — check, then LLVM IR -> native executable
//!   (a package builds to `target/<package-name>`). No binary is produced if checking fails.
//! * `mtnc run [path] [--release]` — build, then execute, forwarding the program's exit code.
//! * `test`/`bench`/`doc`/`fmt` — not implemented yet (later phases).

use mtnc::codegen::Options;
use mtnc::driver;
use mtnc::driver::Target;
use mtnc::package::PackageKind;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 {
        print_usage();
        return ExitCode::FAILURE;
    }

    match args[1].as_str() {
        "check" => cmd_check(&args[2..]),
        "build" => cmd_build(&args[2..], false),
        "run" => cmd_build(&args[2..], true),
        // hidden debug command (Phase 14 M1): prints the package model of a directory
        "__package" => cmd_dump_package(&args[2..]),
        "--help" | "-h" | "help" => {
            println!("{}", HELP);
            ExitCode::SUCCESS
        }
        "--version" | "-V" => {
            println!("mtnc 1.0.0-dev (Phase 14 — modules and packages)");
            ExitCode::SUCCESS
        }
        "test" | "bench" | "doc" | "fmt" => {
            eprintln!(
                "mtnc {}: not yet implemented — this subcommand depends on \
                 compiler stages introduced in later phases of the Document 25 \
                 roadmap (test/bench: Phase 16+, doc/fmt: Phase 23)",
                args[1]
            );
            ExitCode::FAILURE
        }
        other => {
            eprintln!("mtnc: unrecognized subcommand '{}'", other);
            print_usage();
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "Usage: mtnc check [path] [--target native|wasm] [--locked]
       mtnc build [path] [--target native|wasm] [-o <out>] [--release] [--emit-ir] [--locked]
       mtnc run   [path] [--target native|wasm] [--release] [--locked] [-- <program arguments>]
       mtnc --version | --help";

const HELP: &str = "mtnc - the Mountain compiler

Commands:
  check [path]   front end only (parse, resolve, type check, borrow check); no executable
  build [path]   check, then compile to a native executable (a package: target/<name>)
  run [path]     build, run, and exit with the program's own exit code (a panic is 101)

path: a package directory (has mountain.toml), a .mtn file, or any directory; default: .

Options:
  --target <t>   native (default) or wasm: the platform to check/build for (wasm = wasm32-unknown-unknown, Document 21)
  -o <out>       build: where to write the executable (with --target wasm: the output directory)
  --release      build/run: optimise
  --emit-ir      build: print the LLVM IR instead of compiling
  --locked       fail instead of writing mountain.lock (use the recorded versions only)
  --version, -V  print the version
  --help, -h     print this text

Environment: MTN_HOME = cache of git dependencies (default ~/.mountain)";

/// Reads the value of `--target` at `args[*i]` (the flag itself); strict: one value, given once.
fn parse_target_flag(cmd: &str, args: &[String], i: &mut usize, slot: &mut Option<Target>) -> Result<(), ExitCode> {
    if slot.is_some() {
        eprintln!("mtnc {}: the option `--target` is given twice", cmd);
        return Err(ExitCode::FAILURE);
    }
    *i += 1;
    match args.get(*i).map(|s| s.as_str()) {
        Some("native") => *slot = Some(Target::Native),
        Some("wasm") => *slot = Some(Target::Wasm),
        Some(other) => {
            eprintln!("mtnc {}: unknown target '{}': `--target` is `native` or `wasm`", cmd, other);
            return Err(ExitCode::FAILURE);
        }
        None => {
            eprintln!("mtnc {}: `--target` needs a value: `native` or `wasm`", cmd);
            return Err(ExitCode::FAILURE);
        }
    }
    Ok(())
}

fn threads_error(cmd: &str) -> ExitCode {
    eprintln!("mtnc {}: `--threads` (WebAssembly threads) is planned for Phase 22 (Document 21 §9.10a); this build supports single-threaded wasm only", cmd);
    ExitCode::FAILURE
}

fn print_usage() {
    eprintln!("{}", USAGE);
}

fn report(path: &Path, errors: &[String]) {
    for e in errors {
        eprintln!("{}", e);
    }
    eprintln!("  --> {}", path.display());
}

/// Loads and checks the package in `dir`; prints every diagnostic. `Ok(name)` if it is clean.
fn check_package_dir(dir: &Path, locked: bool, target: Target) -> Result<(String, PackageKind, Vec<(PathBuf, usize)>), ()> {
    let (unit, root) = match driver::load_project_unit_for(dir, locked, target) {
        Ok(u) => u,
        Err(errs) => {
            for e in errs {
                if e.starts_with("error:") {
                    eprintln!("{}", e);
                } else {
                    eprintln!("error: {}", e);
                }
            }
            return Err(());
        }
    };
    let name = root.pkg.manifest.name.clone();
    let kind = root.pkg.kind;
    let nfiles = unit.package_files.clone();
    match driver::check_unit(unit) {
        Ok(_) => Ok((name, kind, nfiles)),
        Err(errs) => {
            for e in errs {
                eprintln!("{}", e);
            }
            eprintln!("  --> package `{}` ({})", name, dir.display());
            Err(())
        }
    }
}

/// `mtnc check`: front end only.
fn cmd_check(args: &[String]) -> ExitCode {
    let mut locked = false;
    let mut target_opt: Option<Target> = None;
    let mut input: Option<&String> = None;
    let mut ai = 0;
    while ai < args.len() {
        let a = &args[ai];
        ai += 1;
        match a.as_str() {
            "--target" => {
                ai -= 1;
                if let Err(c) = parse_target_flag("check", args, &mut ai, &mut target_opt) {
                    return c;
                }
                ai += 1;
            }
            "--threads" => return threads_error("check"),
            "--locked" => {
                if locked {
                    eprintln!("mtnc check: the option `--locked` is given twice");
                    return ExitCode::FAILURE;
                }
                locked = true;
            }
            o if o.starts_with('-') => {
                eprintln!("mtnc check: unknown option '{}'\n{}", o, USAGE);
                return ExitCode::FAILURE;
            }
            p => {
                if let Some(first) = input {
                    eprintln!("mtnc check: two paths given (`{}` and `{}`); `check` takes one", first, p);
                    return ExitCode::FAILURE;
                }
                input = Some(a);
            }
        }
    }
    let target = target_opt.unwrap_or(Target::Native);
    let root = match input {
        Some(p) => PathBuf::from(p),
        None => env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    if !root.exists() {
        eprintln!("mtnc check: path does not exist: {}", root.display());
        return ExitCode::FAILURE;
    }
    // units: a package directory or a loose file
    let mut units: Vec<(PathBuf, bool)> = Vec::new();
    collect_units(&root, &mut units);
    if root.is_dir() && root.join("mountain.toml").is_file() {
        // the package's `examples` directory is not part of its module tree, but it is still checked (Document 15 §8.1)
        let ex = root.join("examples");
        if ex.is_dir() {
            collect_units(&ex, &mut units);
        }
    }
    if units.is_empty() {
        println!("mtnc check: no .mtn source files found");
        return ExitCode::SUCCESS;
    }
    let mut failed = 0usize;
    let mut files = 0usize;
    let mut packages = 0usize;
    let mut loose = 0usize;
    // every package of every checked unit, each once (a shared dependency, or a library that is also a unit)
    let mut counted: std::collections::BTreeMap<PathBuf, usize> = std::collections::BTreeMap::new();
    for (path, is_package) in &units {
        if *is_package {
            packages += 1;
            match check_package_dir(path, locked, target) {
                Ok((name, kind, n)) => {
                    for (d, c) in n {
                        counted.insert(d, c);
                    }
                    println!("mtnc check: {} `{}` checked, 0 errors", if kind == PackageKind::Binary { "package" } else { "library" }, name);
                }
                Err(()) => failed += 1,
            }
            continue;
        }
        files += 1;
        loose += 1;
        match fs::read_to_string(path) {
            Ok(src) => {
                if let Err(errors) = driver::check_source_for(&src, target) {
                    failed += 1;
                    report(path, &errors);
                }
            }
            Err(e) => {
                failed += 1;
                eprintln!("mtnc check: could not read {}: {}", path.display(), e);
            }
        }
    }
    files += counted.values().sum::<usize>();
    let total = loose + packages;
    if failed > 0 {
        eprintln!("mtnc check: {} of {} unit(s) have errors", failed, total);
        ExitCode::FAILURE
    } else {
        if packages == 0 {
            println!("mtnc check: checked {} file(s), 0 errors", files);
        } else {
            println!("mtnc check: checked {} package(s) and {} file(s), 0 errors", packages, files);
        }
        ExitCode::SUCCESS
    }
}

/// The units below `root`: a directory with `mountain.toml` is one package (not descended into), every other
/// `.mtn` file is one loose file. `target/` and `.git/` are skipped.
fn collect_units(root: &Path, out: &mut Vec<(PathBuf, bool)>) {
    if root.is_file() {
        if root.extension().and_then(|e| e.to_str()) == Some("mtn") {
            out.push((root.to_path_buf(), false));
        }
        return;
    }
    if root.join("mountain.toml").is_file() {
        out.push((root.to_path_buf(), true));
        return;
    }
    let mut entries: Vec<PathBuf> = match fs::read_dir(root) {
        Ok(e) => e.flatten().map(|e| e.path()).collect(),
        Err(_) => return,
    };
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name == "target" || name == ".git" {
                    continue;
                }
            }
            collect_units(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("mtn") {
            out.push((path, false));
        }
    }
}

/// `mtnc build` / `mtnc run`.
fn cmd_build(args: &[String], run: bool) -> ExitCode {
    let name = if run { "run" } else { "build" };
    let mut input: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut opts = Options::default();
    let mut emit_ir = false;
    let mut locked = false;
    let mut target_opt: Option<Target> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => {
                if let Err(c) = parse_target_flag(name, args, &mut i, &mut target_opt) {
                    return c;
                }
            }
            "--threads" => return threads_error(name),
            "--release" => {
                if opts.release {
                    return dup(name, "--release");
                }
                opts.release = true
            }
            "--locked" => {
                if locked {
                    return dup(name, "--locked");
                }
                locked = true
            }
            "--emit-ir" => {
                if run {
                    eprintln!("mtnc run: unknown option '--emit-ir' (use `mtnc build --emit-ir`)");
                    return ExitCode::FAILURE;
                }
                if emit_ir {
                    return dup(name, "--emit-ir");
                }
                emit_ir = true
            }
            "-o" => {
                if run {
                    eprintln!("mtnc run: unknown option '-o' (use `mtnc build -o <out>`)");
                    return ExitCode::FAILURE;
                }
                if out.is_some() {
                    return dup(name, "-o");
                }
                i += 1;
                match args.get(i) {
                    Some(p) => out = Some(PathBuf::from(p)),
                    None => {
                        eprintln!("mtnc {}: `-o` needs a path", name);
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--" => break,
            other if other.starts_with('-') => {
                eprintln!("mtnc {}: unknown option '{}'\n{}", name, other, USAGE);
                return ExitCode::FAILURE;
            }
            other => {
                if let Some(first) = &input {
                    eprintln!("mtnc {}: two paths given (`{}` and `{}`); `{}` takes one", name, first.display(), other, name);
                    return ExitCode::FAILURE;
                }
                input = Some(PathBuf::from(other))
            }
        }
        i += 1;
    }
    let input = input.unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let target = target_opt.unwrap_or(Target::Native);
    if target == Target::Wasm {
        return build_wasm(&input, name, run, out, &opts, emit_ir, args, locked);
    }
    if input.is_dir() && input.join("mountain.toml").is_file() {
        return build_package(&input, name, run, out, &opts, emit_ir, args, locked);
    }
    let source_path = if input.is_dir() { input.join("main.mtn") } else { input.clone() };
    let src = match fs::read_to_string(&source_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtnc {}: could not read {}: {}", name, source_path.display(), e);
            return ExitCode::FAILURE;
        }
    };
    if emit_ir {
        return match driver::emit_ir(&src, &opts) {
            Ok(ir) => {
                println!("{}", ir);
                ExitCode::SUCCESS
            }
            Err(errors) => {
                report(&source_path, &errors);
                ExitCode::FAILURE
            }
        };
    }
    let exe = match (&out, run) {
        (Some(o), _) => o.clone(),
        (None, true) => env::temp_dir().join(format!("mtnc_run_{}", std::process::id())),
        (None, false) => PathBuf::from(source_path.file_stem().unwrap_or_default()),
    };
    if let Err(errors) = driver::build_executable(&src, &exe, &opts) {
        report(&source_path, &errors);
        eprintln!("mtnc {}: aborting, no executable produced", name);
        return ExitCode::FAILURE;
    }
    finish_build(&exe, run, args)
}

/// `--target wasm` for `build` / `run` (Document 21 §9.1): checks the program for wasm, then writes
/// `<out>/<name>.wasm` + glue; `run` builds into a temporary directory and starts it with Node.
fn build_wasm(input: &Path, cmd: &str, run: bool, out: Option<PathBuf>, opts: &Options, emit_ir: bool, args: &[String], locked: bool) -> ExitCode {
    let is_pkg = input.is_dir() && input.join("mountain.toml").is_file();
    let print_errs = |errs: Vec<String>| {
        for e in errs {
            if e.starts_with("error:") {
                eprintln!("{}", e);
            } else {
                eprintln!("error: {}", e);
            }
        }
        eprintln!("mtnc {}: aborting, no module produced", cmd);
    };
    let (unit, name, default_dir, source_path): (driver::Unit, String, PathBuf, Option<PathBuf>) = if is_pkg {
        let (unit, root) = match driver::load_project_unit_for(input, locked, Target::Wasm) {
            Ok(u) => u,
            Err(errs) => {
                print_errs(errs);
                return ExitCode::FAILURE;
            }
        };
        let name = root.pkg.manifest.name.clone();
        if root.pkg.kind == PackageKind::Library {
            if run {
                eprintln!("mtnc run: `{}` is a library (lib.mtn) and has no `fn main`; there is nothing to run", name);
                return ExitCode::FAILURE;
            }
            return match driver::check_unit(unit) {
                Ok(_) => {
                    eprintln!("mtnc build: library `{}` checked for `--target wasm`; the module of a library (its `export` items) is built from milestone M3 of Phase 15 on", name);
                    ExitCode::FAILURE
                }
                Err(errs) => {
                    print_errs(errs);
                    ExitCode::FAILURE
                }
            };
        }
        let dir = input.join("target").join("wasm").join(&name);
        (unit, name, dir, None)
    } else {
        let source_path = if input.is_dir() { input.join("main.mtn") } else { input.to_path_buf() };
        let src = match fs::read_to_string(&source_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mtnc {}: could not read {}: {}", cmd, source_path.display(), e);
                return ExitCode::FAILURE;
            }
        };
        let unit = match driver::load_single_for(&src, Target::Wasm) {
            Ok(u) => u,
            Err(errors) => {
                report(&source_path, &errors);
                eprintln!("mtnc {}: aborting, no module produced", cmd);
                return ExitCode::FAILURE;
            }
        };
        let stem = source_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "main".to_string());
        let parent = source_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let dir = parent.join(format!("{}-wasm", stem));
        (unit, stem, dir, Some(source_path))
    };
    if emit_ir {
        return match driver::emit_ir_unit_for(unit, opts, Target::Wasm) {
            Ok(ir) => {
                println!("{}", ir);
                ExitCode::SUCCESS
            }
            Err(errs) => {
                match &source_path {
                    Some(sp) => report(sp, &errs),
                    None => print_errs(errs),
                }
                ExitCode::FAILURE
            }
        };
    }
    // the tools are checked before the (slow) compilation, so that a missing one is reported at once
    if driver::find_clang().is_none() {
        eprintln!("mtnc {}: {}", cmd, driver::missing_tool_message("clang"));
        return ExitCode::FAILURE;
    }
    if driver::find_wasm_ld().is_none() {
        eprintln!("mtnc {}: {}", cmd, driver::missing_tool_message("wasm-ld"));
        return ExitCode::FAILURE;
    }
    let node = if run {
        match find_node() {
            Ok(n) => Some(n),
            Err(m) => {
                eprintln!("mtnc run: {}", m);
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let dir = if run {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        env::temp_dir().join(format!("mtnc_run_wasm_{}_{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)))
    } else {
        out.unwrap_or(default_dir)
    };
    let dir_existed = dir.exists();
    if let Err(errs) = driver::build_wasm_unit(unit, &dir, &name, opts) {
        if !dir_existed {
            let _ = fs::remove_dir(&dir); // only if it is empty: a failed build leaves no directory behind
        }
        match &source_path {
            Some(sp) => report(sp, &errs),
            None => {
                for e in errs {
                    eprintln!("{}", e);
                }
            }
        }
        eprintln!("mtnc {}: aborting, no module produced", cmd);
        return ExitCode::FAILURE;
    }
    if !run {
        println!("mtnc build: wrote {}", dir.join(format!("{}.wasm", name)).display());
        return ExitCode::SUCCESS;
    }
    let extra: Vec<&String> = match args.iter().position(|a| a == "--") {
        Some(p) => args[p + 1..].iter().collect(),
        None => Vec::new(),
    };
    let status = Command::new(node.unwrap()).arg(dir.join(format!("{}.js", name))).args(extra).status();
    let _ = fs::remove_dir_all(&dir);
    match status {
        Ok(s) => match s.code() {
            Some(c) => ExitCode::from((c & 0xff) as u8),
            None => {
                eprintln!("mtnc run: the program was terminated by a signal");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("mtnc run: could not start `node`: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// `node` of version 20 or newer (Document 21 §9.1).
fn find_node() -> Result<String, String> {
    let out = Command::new("node").arg("--version").output().map_err(|_| "`--target wasm` needs Node.js 20 or newer to run the module (`node` was not found); install it from https://nodejs.org".to_string())?;
    let v = String::from_utf8_lossy(&out.stdout).trim().trim_start_matches('v').to_string();
    let major: u32 = v.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
    if major < 20 {
        return Err(format!("`--target wasm` needs Node.js 20 or newer to run the module, found `node` {}", if v.is_empty() { "of unknown version".to_string() } else { v }));
    }
    Ok("node".to_string())
}

fn dup(name: &str, flag: &str) -> ExitCode {
    eprintln!("mtnc {}: the option `{}` is given twice", name, flag);
    ExitCode::FAILURE
}

/// After a successful build: report it, or (for `run`) execute the program and forward its exit code.
fn finish_build(exe: &Path, run: bool, args: &[String]) -> ExitCode {
    if !run {
        println!("mtnc build: wrote {}", exe.display());
        return ExitCode::SUCCESS;
    }
    let extra: Vec<&String> = match args.iter().position(|a| a == "--") {
        Some(p) => args[p + 1..].iter().collect(),
        None => Vec::new(),
    };
    // `spawn` returns once the program has been started (exec done), so the file can be unlinked at once: a Ctrl-C
    // or a kill while the program runs then leaves no temporary executable behind
    let status = Command::new(exe).args(extra).spawn().and_then(|mut child| {
        let _ = fs::remove_file(exe);
        child.wait()
    });
    let _ = fs::remove_file(exe);
    match status {
        Ok(s) => match s.code() {
            Some(c) => ExitCode::from((c & 0xff) as u8),
            None => {
                eprintln!("mtnc run: the program was terminated by a signal");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("mtnc run: could not start the program: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// `mtnc build|run` of a package directory.
fn build_package(dir: &Path, name: &str, run: bool, out: Option<PathBuf>, opts: &Options, emit_ir: bool, args: &[String], locked: bool) -> ExitCode {
    let (unit, root) = match driver::load_project_unit(dir, locked) {
        Ok(u) => u,
        Err(errs) => {
            for e in errs {
                if e.starts_with("error:") {
                    eprintln!("{}", e);
                } else {
                    eprintln!("error: {}", e);
                }
            }
            eprintln!("mtnc {}: aborting, no executable produced", name);
            return ExitCode::FAILURE;
        }
    };
    if root.pkg.kind == PackageKind::Library {
        if run {
            eprintln!("mtnc run: `{}` is a library (lib.mtn) and has no `fn main`; there is nothing to run", root.pkg.manifest.name);
            return ExitCode::FAILURE;
        }
        return match driver::check_unit(unit) {
            Ok(_) => {
                println!("library `{}` checked (no executable; `.mtnlib` artifacts arrive with Phase 24)", root.pkg.manifest.name);
                ExitCode::SUCCESS
            }
            Err(errs) => {
                for e in errs {
                    eprintln!("{}", e);
                }
                ExitCode::FAILURE
            }
        };
    }
    if emit_ir {
        return match driver::emit_ir_unit(unit, opts) {
            Ok(ir) => {
                println!("{}", ir);
                ExitCode::SUCCESS
            }
            Err(errs) => {
                for e in errs {
                    eprintln!("{}", e);
                }
                ExitCode::FAILURE
            }
        };
    }
    let mut target_created = false;
    let exe = match (&out, run) {
        (Some(o), _) => o.clone(),
        (None, true) => env::temp_dir().join(format!("mtnc_run_{}", std::process::id())),
        (None, false) => {
            let t = dir.join("target");
            target_created = !t.exists();
            if let Err(e) = fs::create_dir_all(&t) {
                eprintln!("mtnc build: could not create {}: {}", t.display(), e);
                return ExitCode::FAILURE;
            }
            t.join(&root.pkg.manifest.name)
        }
    };
    if let Err(errs) = driver::build_executable_unit(unit, &exe, opts) {
        if target_created {
            let _ = fs::remove_dir(dir.join("target")); // only if it is empty: a failed build leaves no directory behind
        }
        for e in errs {
            eprintln!("{}", e);
        }
        eprintln!("mtnc {}: aborting, no executable produced", name);
        return ExitCode::FAILURE;
    }
    finish_build(&exe, run, args)
}

/// Hidden: `mtnc __package <dir>` loads the package in `<dir>` and prints its model (Phase 14 M1).
fn cmd_dump_package(args: &[String]) -> ExitCode {
    let root = PathBuf::from(args.first().map(|s| s.as_str()).unwrap_or("."));
    match mtnc::package::load_package(&root) {
        Ok(p) => {
            print!("{}", p.dump());
            ExitCode::SUCCESS
        }
        Err(errs) => {
            for e in errs {
                eprintln!("error: {}", e);
            }
            ExitCode::FAILURE
        }
    }
}
