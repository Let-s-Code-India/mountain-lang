//! Phase 14 M1: manifest (TOML subset + validation), semver and package discovery.
//! Directories are per-call unique temp directories (pid + counter) and are removed afterwards.
mod common;
use mtnc::package::{self, DepSource, GitRef, PackageKind};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let d = common::fresh(std::env::temp_dir().join(format!("mtn_p14m1_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))));
        fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    fn file(&self, rel: &str, text: &str) {
        let p = self.0.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const MIN: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

fn errs(text: &str) -> Vec<String> {
    match package::parse_manifest(text) {
        Ok(_) => panic!("should have been rejected:\n{}", text),
        Err(es) => es.iter().map(|e| e.render("mountain.toml")).collect(),
    }
}

fn one_err(text: &str) -> String {
    let e = errs(text);
    assert_eq!(e.len(), 1, "{:?}", e);
    e[0].clone()
}

// ---------------------------------------------------------------- valid manifests

#[test]
fn valid_manifest_from_doc15_examples() {
    let m = package::parse_manifest(
        "[package]\nname = \"my-trading-engine\"\nversion = \"0.1.0\"\nauthors = [\"Your Name\"]\nedition = \"2026\"\n\n[dependencies]\nhttp-toolkit = \"1.2.0\"\njson-parser = \"=0.9.4\"\nmath-extras = \">=2.0, <2.5\"\nlocal-utils = { path = \"../local-utils\" }\nchecked = { path = \"../c\", version = \"1.2.0\" }\ngitdep = { git = \"https://example.org/r.git\", tag = \"v1\" }\n\n[targets]\nnative = true\nwasm = true\n",
    )
    .unwrap();
    assert_eq!(m.name, "my-trading-engine");
    assert_eq!(m.version.to_string(), "0.1.0");
    assert_eq!(m.edition.as_deref(), Some("2026"));
    assert_eq!(m.authors, vec!["Your Name".to_string()]);
    assert!(m.native && m.wasm);
    let names: Vec<&str> = m.dependencies.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["checked", "gitdep", "http-toolkit", "json-parser", "local-utils", "math-extras"]);
    let h = m.dependencies.iter().find(|d| d.name == "http-toolkit").unwrap();
    assert_eq!(h.ident, "http_toolkit");
    assert!(matches!(&h.source, DepSource::Registry { req } if req.to_string() == ">=1.2.0, <2.0.0"));
    let g = m.dependencies.iter().find(|d| d.name == "gitdep").unwrap();
    assert!(matches!(&g.source, DepSource::Git { reference: GitRef::Tag(t), .. } if t == "v1"));
    let c = m.dependencies.iter().find(|d| d.name == "checked").unwrap();
    // `version` with `git` is allowed (ruling 2026-11-30)
    let m2 = package::parse_manifest("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = { git = \"https://e.org/x.git\", tag = \"v1\", version = \"1.2.0\" }\n").unwrap();
    assert!(matches!(&m2.dependencies[0].source, DepSource::Git { req: Some(r), .. } if r.to_string() == ">=1.2.0, <2.0.0"));
    assert!(matches!(&c.source, DepSource::Path { req: Some(_), .. }));
}

#[test]
fn minimal_manifest_has_defaults() {
    let m = package::parse_manifest(MIN).unwrap();
    assert!(m.native && !m.wasm && m.dependencies.is_empty() && m.edition.is_none() && m.authors.is_empty());
}

#[test]
fn git_forms() {
    let rev = "0123456789abcdef0123456789abcdef01234567";
    for (extra, ok) in [
        ("", true),
        (", rev = \"0123456789abcdef0123456789abcdef01234567\"", true),
        (", tag = \"v1.0\"", true),
        (", branch = \"main\"", true),
        (", branch = \"feature/x\"", true),
        (", rev = \"abc\"", false),
        (", rev = \"0123456789ABCDEF0123456789abcdef01234567\"", false),
        (", tag = \"a\", branch = \"b\"", false),
        (", rev = \"0123456789abcdef0123456789abcdef01234567\", tag = \"t\"", false),
        (", tag = \"\"", false),
        (", tag = \"-x\"", false),
        (", branch = \"a b\"", false),
        (", tag = 3", false),
    ] {
        let text = format!("{}[dependencies]\nd = {{ git = \"https://x.org/r\"{} }}\n", MIN, extra);
        assert_eq!(package::parse_manifest(&text).is_ok(), ok, "{}", text);
    }
    let _ = rev;
}

// ---------------------------------------------------------------- exact error texts (at least 15)

#[test]
fn exact_error_texts() {
    let cases: Vec<(&str, &str)> = vec![
        ("", "mountain.toml:1:1: the manifest has no [package] table; start with `[package]`, `name = \"...\"`, `version = \"0.1.0\"`"),
        ("[package]\nversion = \"1.0.0\"\n", "mountain.toml:1:1: [package] has no `name`; add for example `name = \"my-app\"`"),
        ("[package]\nname = \"a\"\n", "mountain.toml:1:1: [package] has no `version`; add for example `version = \"0.1.0\"`"),
        ("[package]\nname = \"a\"\nversion = \"1.0\"\n", "mountain.toml:3:11: bad `version`: `1.0` is not a full version; write MAJOR.MINOR.PATCH, for example 1.2.0"),
        ("[package]\nname = \"a\"\nversion = 1\n", "mountain.toml:3:11: `version` in [package] must be a string, found an integer"),
        ("[package]\nname = \"A\"\nversion = \"1.0.0\"\n", "mountain.toml:2:8: `A` is not a valid package name: it must start with a lowercase ASCII letter"),
        ("[package]\nname = \"a b\"\nversion = \"1.0.0\"\n", "mountain.toml:2:8: `a b` is not a valid package name: ` ` is not allowed; use lowercase ASCII letters, digits, `-` and `_`"),
        ("[package]\nname = \"std\"\nversion = \"1.0.0\"\n", "mountain.toml:2:8: the package name `std` is not allowed: reserved name: `std` is the standard library; choose another name"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\nedition = \"2021\"\n", "mountain.toml:4:11: unsupported edition \"2021\"; the only edition is \"2026\""),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\ncolour = \"x\"\n", "mountain.toml:4:1: unknown key `colour` in [package]; the keys are name, version, authors, edition"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[build]\n", "mountain.toml:4:1: unknown table [build]; the tables are [package], [dependencies], [targets]"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[targets]\nnative = \"yes\"\n", "mountain.toml:5:10: `native` in [targets] must be true or false, found a string"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[targets]\narm = true\n", "mountain.toml:5:1: unknown key `arm` in [targets]; the keys are native and wasm"),
        ("name = \"a\"\n[package]\nname = \"a\"\nversion = \"1.0.0\"\n", "mountain.toml:1:1: the key `name` is outside any table; put it under [package], [dependencies] or [targets]"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = \"^1.0\"\n", "mountain.toml:5:5: bad version requirement for `x`: `^1.0`: `^` is not supported; a plain version such as \"1.2.0\" already means \"compatible with 1.2.0\""),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = { path = \"p\", git = \"g\" }\n", "mountain.toml:5:5: the dependency `x` has both `path` and `git`; choose one"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = {}\n", "mountain.toml:5:5: the dependency `x` needs `path = \"...\"` or `git = \"...\"`"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = { path = \"p\", colour = 1 }\n", "mountain.toml:5:19: unknown key `colour` in the dependency `x`; the keys are path, version, git, rev, tag, branch"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = { git = \"g\", tag = \"a\", branch = \"b\" }\n", "mountain.toml:5:29: the dependency `x` has `tag` and `branch`; use only one of `rev`, `tag`, `branch`"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = { path = \"\" }\n", "mountain.toml:5:14: `path` of the dependency `x` is empty"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nstd = \"1.0.0\"\n", "mountain.toml:5:1: the dependency name `std` is not allowed: reserved name: `std` is the standard library"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nBad = \"1.0.0\"\n", "mountain.toml:5:1: bad dependency name: `Bad` is not a valid package name: it must start with a lowercase ASCII letter"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx = 5\n", "mountain.toml:5:5: the dependency `x` must be a version string or an inline table, found an integer"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\na = { path = \"..\" }\n", "mountain.toml:5:1: the package `a` lists itself as a dependency"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\n[dependencies]\nx-y = \"1.0.0\"\nx_y = \"1.0.0\"\n", "mountain.toml:6:1: the dependencies `x-y` and `x_y` would both be imported as `x_y`; rename one (`-` and `_` count as the same letter)"),
        ("[package]\nname = \"a\"\nversion = \"1.0.0\"\nversion = \"1.0.1\"\n", "mountain.toml:4:1: duplicate key `version` (first defined on line 3)"),
        ("[package]\nname = \"a\"\n[package]\n", "mountain.toml:3:1: the table `[package]` is defined twice (first on line 1); merge the two"),
        ("[package]\nname = \"a\nversion = \"1.0.0\"\n", "mountain.toml:2:8: this string is never closed (missing `\"` before the end of the line)"),
        ("[dependencies]\nx = { git = \"g\", version = \"1.x\" }\n[package]\nname = \"a\"\nversion = \"1.0.0\"\n", "mountain.toml:2:28: bad version requirement for `x`: `1.x`: wildcards are not supported; write a version such as 1.2.0"),
    ];
    assert!(cases.len() >= 15);
    for (text, want) in cases {
        let got = errs(text);
        assert!(got.iter().any(|g| g == want), "for:\n{}\nwanted: {}\ngot: {:#?}", text, want, got);
    }
}

#[test]
fn several_errors_are_reported_together_in_line_order() {
    let e = errs("[package]\nname = \"A\"\nversion = \"x\"\nedition = \"1999\"\n[targets]\nwasm = 1\n");
    assert_eq!(e.len(), 4, "{:#?}", e);
    let lines: Vec<usize> = e.iter().map(|s| s.split(':').nth(1).unwrap().parse().unwrap()).collect();
    assert!(lines.windows(2).all(|w| w[0] <= w[1]), "{:?}", lines);
}

#[test]
fn reserved_and_keyword_names() {
    for bad in ["thread", "channel", "print", "Atomic", "match", "fn", "self"] {
        // lowercase-only names reach the reserved check; capitalised ones fail the name rule first
        let text = format!("[package]\nname = \"ok\"\nversion = \"1.0.0\"\n[dependencies]\n{} = \"1.0.0\"\n", bad);
        assert!(package::parse_manifest(&text).is_err(), "{}", bad);
    }
    // only syntax keywords are rejected (ruling 2026-11-30); `server`, `message`, `default` are fine as package names
    for ok in ["server", "message", "default", "align"] {
        assert!(package::parse_manifest(&format!("[package]\nname = \"{}\"\nversion = \"1.0.0\"\n", ok)).is_ok(), "{}", ok);
    }
    assert!(package::parse_manifest("[package]\nname = \"match\"\nversion = \"1.0.0\"\n").is_err());
}

#[test]
fn syntax_errors_name_line_and_column() {
    assert_eq!(one_err("[package\n"), "mountain.toml:1:9: expected `]` to close the table header, found the end of the line");
    assert_eq!(one_err("[package]\nname \"a\"\n"), "mountain.toml:2:6: expected `=` after the key `name`, found `\"`");
    assert_eq!(one_err("[package]\nname = \n"), "mountain.toml:2:8: expected a value (a string, number, `true`/`false`, array or inline table), found the end of the line");
    assert_eq!(one_err("[package]\nname = \"a\" x\n"), "mountain.toml:2:12: unexpected `x` after the value; put each entry on its own line");
    assert_eq!(one_err("[a.b]\n"), "mountain.toml:1:3: dotted table names like `[a.x]` are not supported; use one of the tables `[package]`, `[dependencies]`, `[targets]`");
}

#[test]
fn robustness_on_hostile_files() {
    for bytes in [
        &b""[..],
        b"\xef\xbb\xbf",
        b"\xff\xff\xff",
        b"[package]\nname = \"a\"\nversion = \"1.0.0\"\n\x00",
        b"[package]\r\nname = \"a\"\r\nversion = \"1.0.0\"\r\n",
        b"[[[[[[[[",
        b"= = = =",
        b"\"\"\"",
        b"a = 99999999999999999999999999999999999999",
    ] {
        let _ = package::parse_manifest_bytes(bytes);
    }
    // CRLF and BOM are accepted
    assert!(package::parse_manifest_bytes(b"\xef\xbb\xbf[package]\r\nname = \"a\"\r\nversion = \"1.0.0\"\r\n").is_ok());
    // a file with a NUL byte is an error, not a panic
    assert!(package::parse_manifest("[package]\nname = \"a\"\nversion = \"1.0.0\"\n\u{0}").is_err());
    // very large input
    let huge = format!("{}# {}\n", MIN, "x".repeat(2_000_000));
    assert!(package::parse_manifest(&huge).is_err());
    let many: String = (0..20000).map(|i| format!("d{} = \"1.0.0\"\n", i)).collect();
    let r = package::parse_manifest(&format!("{}[dependencies]\n{}", MIN, many));
    assert!(r.is_ok());
}

// ---------------------------------------------------------------- package discovery

fn dump(t: &Tmp) -> String {
    package::load_package(t.path()).unwrap_or_else(|e| panic!("{:#?}", e)).dump()
}

fn load_err(t: &Tmp) -> Vec<String> {
    package::load_package(t.path()).map(|_| ()).unwrap_err()
}

#[test]
fn doc15_example_tree_and_the_utils_collision() {
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    t.file("main.mtn", "fn main() {}\n");
    t.file("user.mtn", "");
    t.file("network/server.mtn", "");
    t.file("network/client.mtn", "");
    t.file("network/utils.mtn", "");
    t.file("parsing/utils.mtn", "");
    let d = dump(&t);
    assert_eq!(
        d,
        "package app 0.1.0 (binary)\nroot: main.mtn\nmodules:\n  network (namespace)\n  network::client = network/client.mtn\n  network::server = network/server.mtn\n  network::utils = network/utils.mtn\n  parsing (namespace)\n  parsing::utils = parsing/utils.mtn\n  user = user.mtn\ndependencies:\ntargets: native=true wasm=false\n"
    );
}

#[test]
fn file_and_directory_of_the_same_name_is_one_module() {
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    t.file("lib.mtn", "");
    t.file("network.mtn", "");
    t.file("network/server.mtn", "");
    let p = package::load_package(t.path()).unwrap();
    assert_eq!(p.kind, PackageKind::Library);
    let d = p.dump();
    assert!(d.contains("  network = network.mtn\n  network::server = network/server.mtn\n"), "{}", d);
    assert!(!d.contains("(namespace)"), "{}", d);
}

#[test]
fn skipped_directories_and_other_files() {
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    t.file("main.mtn", "");
    for d in ["target", "tests", "examples", "benches", ".git", ".hidden"] {
        t.file(&format!("{}/Weird Name.mtn", d), "");
        t.file(&format!("{}/x.mtn", d), "");
    }
    t.file("src2/target/inner.mtn", "");
    t.file("README.md", "");
    t.file("notes.txt", "");
    t.file(".dot.mtn", "");
    let d = dump(&t);
    assert_eq!(d, "package app 0.1.0 (binary)\nroot: main.mtn\nmodules:\n  src2 (namespace)\ndependencies:\ntargets: native=true wasm=false\n");
}

#[test]
fn main_xor_lib() {
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    let e = load_err(&t);
    assert!(e[0].contains("has neither main.mtn (binary) nor lib.mtn (library)"), "{:?}", e);
    t.file("main.mtn", "");
    t.file("lib.mtn", "");
    let e = load_err(&t);
    assert!(e[0].contains("has both main.mtn and lib.mtn"), "{:?}", e);
}

#[test]
fn module_name_validation() {
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    t.file("main.mtn", "");
    t.file("Foo.mtn", "");
    t.file("my-mod.mtn", "");
    t.file("9lives.mtn", "");
    t.file("std.mtn", "");
    t.file("thread.mtn", "");
    t.file("match.mtn", "");
    t.file("Bad Dir/x.mtn", "");
    t.file("ünï.mtn", "");
    t.file("ok_name.mtn", "");
    t.file("server.mtn", ""); // a domain keyword is fine
    let e = load_err(&t).join("\n");
    assert!(e.contains("Foo.mtn` cannot be a module: module names are lowercase ASCII letters, digits and `_`, not starting with a digit (Document 15 §8.1); rename it to `foo.mtn`"), "{}", e);
    assert!(e.contains("my-mod.mtn` cannot be a module"), "{}", e);
    assert!(e.contains("9lives.mtn` cannot be a module"), "{}", e);
    assert!(e.contains("std.mtn` cannot be a module: reserved name: `std` is the standard library; rename it (Document 15 §8.4)"), "{}", e);
    assert!(e.contains("thread.mtn` cannot be a module: reserved name: `thread` is a compiler-known name"), "{}", e);
    assert!(e.contains("match.mtn` cannot be a module: reserved name: `match` is a keyword"), "{}", e);
    assert!(e.contains("the directory") && e.contains("Bad Dir` cannot be a module"), "{}", e);
    assert!(e.contains("ünï.mtn` cannot be a module"), "{}", e);
    assert!(!e.contains("ok_name"), "{}", e);
    assert!(!e.contains("server.mtn"), "{}", e);
}

#[test]
fn listing_is_sorted_and_stable() {
    // create the same tree in two different orders; the model must be byte-identical
    let names = ["zeta.mtn", "alpha.mtn", "m/b.mtn", "m/a.mtn", "k/z/y.mtn", "beta.mtn", "a_1.mtn"];
    let mut dumps = Vec::new();
    for order in [names.to_vec(), names.iter().rev().cloned().collect::<Vec<_>>()] {
        let t = Tmp::new();
        t.file("mountain.toml", MIN);
        t.file("main.mtn", "");
        for n in order {
            t.file(n, "");
        }
        dumps.push(dump(&t));
    }
    assert_eq!(dumps[0], dumps[1]);
    let d = &dumps[0];
    let pos = |s: &str| d.find(s).unwrap_or_else(|| panic!("{}", s));
    assert!(pos("  a_1 =") < pos("  alpha =") && pos("  alpha =") < pos("  beta =") && pos("  k (namespace)") < pos("  k::z") && pos("  m::a") < pos("  m::b") && pos("  m::b") < pos("  zeta ="));
}

#[cfg(unix)]
#[test]
fn symlinks_and_odd_names_are_errors_not_panics() {
    use std::os::unix::ffi::OsStrExt;
    let t = Tmp::new();
    t.file("mountain.toml", MIN);
    t.file("main.mtn", "");
    t.file("real/x.mtn", "");
    std::os::unix::fs::symlink(t.path().join("real"), t.path().join("link")).unwrap();
    std::os::unix::fs::symlink(t.path().join("real/x.mtn"), t.path().join("alias.mtn")).unwrap();
    // a symlink loop below a skipped directory is never followed
    fs::create_dir_all(t.path().join("target")).unwrap();
    std::os::unix::fs::symlink(t.path(), t.path().join("target/loop")).unwrap();
    // a non-UTF-8 file name
    let bad = std::ffi::OsStr::from_bytes(b"bad\xff.mtn");
    fs::write(t.path().join(bad), "").unwrap();
    let e = load_err(&t).join("\n");
    assert!(e.contains("link: symbolic links inside a package are not supported") || e.contains("/link: symbolic links"), "{}", e);
    assert!(e.contains("alias.mtn: symbolic links"), "{}", e);
    assert!(e.contains("is not valid UTF-8"), "{}", e);
    assert!(!e.contains("loop"), "{}", e);
}

#[test]
fn manifest_errors_come_first_with_the_file_path() {
    let t = Tmp::new();
    t.file("mountain.toml", "[package]\nname = \"a\"\n");
    t.file("main.mtn", "");
    let e = load_err(&t);
    assert!(e[0].contains("mountain.toml:1:1: [package] has no `version`"), "{:?}", e);
    let t2 = Tmp::new();
    t2.file("main.mtn", "");
    let e = load_err(&t2);
    assert!(e[0].contains("cannot read the manifest"), "{:?}", e);
}

// ---------------------------------------------------------------- the hidden debug command

#[test]
fn hidden_package_command_prints_the_model() {
    let t = Tmp::new();
    t.file("mountain.toml", "[package]\nname = \"demo-app\"\nversion = \"1.4.2\"\n[dependencies]\nhttp-toolkit = \"1.2.0\"\nloc = { path = \"../loc\", version = \"0.3\" }\ng = { git = \"/tmp/r\", branch = \"dev\" }\n");
    t.file("main.mtn", "");
    t.file("a/b.mtn", "");
    let out = Command::new(env!("CARGO_BIN_EXE_mtnc")).arg("__package").arg(t.path()).output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "package demo-app 1.4.2 (binary)\nroot: main.mtn\nmodules:\n  a (namespace)\n  a::b = a/b.mtn\ndependencies:\n  g as g : git /tmp/r (branch dev)\n  http-toolkit as http_toolkit : registry >=1.2.0, <2.0.0\n  loc as loc : path ../loc (needs >=0.3.0, <0.4.0)\ntargets: native=true wasm=false\n"
    );
    let bad = Tmp::new();
    bad.file("mountain.toml", "[package]\n");
    let out = Command::new(env!("CARGO_BIN_EXE_mtnc")).arg("__package").arg(bad.path()).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("mountain.toml:1:1:"));
}
