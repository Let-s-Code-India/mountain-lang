//! Phase 14 M4: dependencies, `import`, packages, the dependency graph, the orphan rule and `mountain.lock`
//! (Document 15 §8.6, §8.9, §8.13, §8.14). Every project lives in its own unique temp directory; each rejection is
//! checked through `mtnc check` AND `mtnc build`.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A workspace: a directory holding several package directories (`app/`, `lib/`, ...). Removed on drop.
struct Ws(PathBuf);

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Ws {
    fn app(&self) -> PathBuf {
        self.0.join("app")
    }
    fn dir(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

fn ws(files: &[(&str, &str)]) -> Ws {
    let w = Ws(common::unique_dir("p14m4"));
    for (n, text) in files {
        write(&w.0, n, text);
    }
    w
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn mtnc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mtnc"))
}

fn text(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn manifest(name: &str, version: &str, deps: &str) -> String {
    format!("[package]\nname = \"{}\"\nversion = \"{}\"\n\n[dependencies]\n{}\n", name, version, deps)
}

/// `mtnc run <ws>/app`
fn run_app(w: &Ws, extra: &[&str]) -> (String, bool, String) {
    let o = mtnc().arg("run").arg(w.app()).args(extra).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), o.status.success(), text(&o).replace(w.0.to_str().unwrap(), "<ws>"))
}

fn runs(files: &[(&str, &str)], want: &str) -> Ws {
    let w = ws(files);
    let (out, ok, all) = run_app(&w, &[]);
    assert!(ok, "run failed:\n{}", all);
    assert_eq!(out, want);
    w
}

/// `check` and `build` of `<ws>/app` must both fail and mention every needle; returns the `check` text.
fn rejects(files: &[(&str, &str)], needles: &[&str]) -> String {
    let w = ws(files);
    rejects_in(&w, &[], needles)
}

fn rejects_in(w: &Ws, extra: &[&str], needles: &[&str]) -> String {
    let mut first = String::new();
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(w.app()).args(extra).output().unwrap();
        let all = text(&o).replace(w.0.to_str().unwrap(), "<ws>");
        assert!(!o.status.success(), "{} should fail:\n{}", cmd, all);
        for n in needles {
            assert!(all.contains(n), "{}: expected `{}` in:\n{}", cmd, n, all);
        }
        if first.is_empty() {
            first = all;
        }
    }
    first
}

fn accepts(files: &[(&str, &str)]) -> Ws {
    let w = ws(files);
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(w.app()).output().unwrap();
        assert!(o.status.success(), "{} should succeed:\n{}", cmd, text(&o));
    }
    w
}

const LIB_V1: &str = "[package]\nname = \"lib\"\nversion = \"1.2.0\"\n";

fn app_with_lib() -> String {
    manifest("app", "0.1.0", "lib = { path = \"../lib\" }")
}

// ====================================================================================== programs that run

#[test]
fn library_and_binary_with_generics_traits_dyn_closures_and_threads() {
    runs(
        &[
            ("engine/mountain.toml", "[package]\nname = \"engine\"\nversion = \"0.3.1\"\n"),
            (
                "engine/lib.mtn",
                "pub trait Shape { fn area(borrow self) -> i32; }\npub struct Sq { pub side: i32 }\nimpl Shape for Sq { fn area(borrow self) -> i32 { return self.side * self.side; } }\npub fn boxed(n: i32) -> Box<dyn Shape> { return Box::new(Sq { side: n }); }\npub struct Wrapper<T> { pub v: T }\nimpl<T> Wrapper<T> {\n    pub fn new(v: T) -> Wrapper<T> { return Wrapper { v: v }; }\n    pub fn into_inner(self) -> T { return self.v; }\n}\npub fn apply(f: fn(i32) -> i32, x: i32) -> i32 { return f(x); }\npub fn in_thread(n: i32) -> i32 {\n    let h = spawn move { n * 2 };\n    return h.join();\n}\npub fn through_channel(n: i32) -> i32 {\n    let (tx, rx) = channel::<i32>(4);\n    let t = thread::spawnOS(move || { tx.send(n + 1); 0 });\n    let got = match rx.recv() { Some(v) => v, None => 0 };\n    t.join();\n    return got;\n}\n",
            ),
            ("app/mountain.toml", &manifest("app", "1.0.0", "engine = { path = \"../engine\", version = \"0.3.0\" }")),
            (
                "app/main.mtn",
                "import engine;\nuse engine::{Shape, Wrapper};\nstruct Circle { r: i32 }\nimpl Shape for Circle { fn area(borrow self) -> i32 { return 3 * self.r * self.r; } }\nfn main() {\n    let b = engine::boxed(4);\n    println(b.area());\n    let c: Box<dyn Shape> = Box::new(Circle { r: 2 });\n    println(c.area());\n    let w = Wrapper::new(41);\n    println(w.into_inner() + 1);\n    println(engine::apply(|x| x * 3, 5));\n    println(engine::in_thread(21));\n    println(engine::through_channel(9));\n}\n",
            ),
        ],
        "16\n12\n42\n15\n42\n10\n",
    );
}

#[test]
fn three_package_chain_each_package_imports_only_its_own_dependencies() {
    runs(
        &[
            ("base/mountain.toml", "[package]\nname = \"base\"\nversion = \"1.0.0\"\n"),
            ("base/lib.mtn", "pub fn seed() -> i32 { return 40; }\n"),
            ("mid/mountain.toml", &manifest("mid", "1.0.0", "base = { path = \"../base\" }")),
            ("mid/lib.mtn", "import base;\npub fn value() -> i32 { return base::seed() + 1; }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "mid = { path = \"../mid\" }")),
            ("app/main.mtn", "import mid;\nfn main() { println(mid::value() + 1); }\n"),
        ],
        "42\n",
    );
}

#[test]
fn diamond_dependency_is_compiled_once() {
    runs(
        &[
            ("c/mountain.toml", "[package]\nname = \"c\"\nversion = \"1.0.0\"\n"),
            ("c/lib.mtn", "pub struct Tag { pub n: i32 }\npub fn make(n: i32) -> Tag { return Tag { n: n }; }\npub fn read(t: borrow Tag) -> i32 { return t.n; }\n"),
            ("a/mountain.toml", &manifest("a", "1.0.0", "c = { path = \"../c\" }")),
            ("a/lib.mtn", "import c;\npub fn from_a() -> c::Tag { return c::make(1); }\n"),
            ("b/mountain.toml", &manifest("b", "1.0.0", "c = { path = \"../c\" }")),
            ("b/lib.mtn", "import c;\npub fn from_b() -> c::Tag { return c::make(2); }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "a = { path = \"../a\" }\nb = { path = \"../b\" }\nc = { path = \"../c\" }")),
            ("app/main.mtn", "import a;\nimport b;\nimport c;\nfn main() {\n    let x = a::from_a();\n    let y = b::from_b();\n    println(c::read(borrow x) * 10 + c::read(borrow y));\n}\n"),
        ],
        "12\n",
    );
}

#[test]
fn the_same_package_reached_through_different_relative_paths_is_one_package() {
    runs(
        &[
            ("c/mountain.toml", "[package]\nname = \"c\"\nversion = \"1.0.0\"\n"),
            ("c/lib.mtn", "pub fn one() -> i32 { return 1; }\n"),
            ("a/mountain.toml", &manifest("a", "1.0.0", "c = { path = \"../c\" }")),
            ("a/lib.mtn", "import c;\npub fn a() -> i32 { return c::one() + 10; }\n"),
            // `../a/../c` and `./../c` are the same directory as `../c`
            ("app/mountain.toml", &manifest("app", "1.0.0", "a = { path = \"../a\" }\nc = { path = \"../a/../c\" }")),
            ("app/main.mtn", "import a;\nimport c;\nfn main() { println(a::a() + c::one()); }\n"),
        ],
        "12\n",
    );
}

#[test]
fn import_as_and_use_after_import_and_full_paths() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 5; }\npub struct P { pub x: i32 }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib as l;\nuse l::P;\nuse l::f as g;\nfn main() {\n    let p = P { x: 2 };\n    println(g() + l::f() + p.x);\n}\n"),
        ],
        "12\n",
    );
}

#[test]
fn a_package_name_with_a_dash_is_imported_with_an_underscore() {
    runs(
        &[
            ("http-toolkit/mountain.toml", "[package]\nname = \"http-toolkit\"\nversion = \"2.0.0\"\n"),
            ("http-toolkit/lib.mtn", "pub fn status() -> i32 { return 200; }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "http-toolkit = { path = \"../http-toolkit\" }")),
            ("app/main.mtn", "import http_toolkit;\nfn main() { println(http_toolkit::status()); }\n"),
        ],
        "200\n",
    );
}

#[test]
fn a_dependency_can_have_modules_and_a_pub_use_facade() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub use shapes::sq::Square;\npub use shapes::sq::make;\n"),
            ("lib/shapes/sq.mtn", "pub struct Square { pub side: i32 }\npub fn make(n: i32) -> Square { return Square { side: n }; }\nimpl Square { pub fn area(borrow self) -> i32 { return self.side * self.side; } }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nuse lib::Square;\nfn main() {\n    let s: Square = lib::make(6);\n    println(s.area());\n    let t = lib::shapes::sq::make(2);\n    println(t.area());\n}\n"),
        ],
        "36\n4\n",
    );
}

// ====================================================================================== import scoping

#[test]
fn import_is_scoped_like_use_other_modules_need_their_own_import() {
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nuse other::g;\nfn main() { println(g()); println(lib::f()); }\n"),
            ("app/other.mtn", "pub fn g() -> i32 { return lib::f(); }\n"),
        ],
        &["lib", "other.mtn"],
    );
    assert!(t.contains("unknown module or item `lib`"), "{}", t);
}

#[test]
fn an_import_in_a_module_works_in_that_module_and_in_its_inline_modules() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 3; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "use other::g;\nfn main() { println(g()); }\n"),
            ("app/other.mtn", "import lib;\npub fn g() -> i32 { return lib::f() + inner::h(); }\nmod inner {\n    pub fn h() -> i32 { return lib::f() * 10; }\n}\n"),
        ],
        "33\n",
    );
}

#[test]
fn importing_a_package_that_is_not_in_dependencies_names_the_manifest() {
    rejects(
        &[
            ("app/mountain.toml", &manifest("app", "0.1.0", "")),
            ("app/main.mtn", "import ghost;\nfn main() {}\n"),
        ],
        &["`import ghost;`", "not listed in `[dependencies]` of mountain.toml", "add `ghost = { path"],
    );
}

#[test]
fn two_imports_with_the_same_identifier_are_an_error() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nimport lib;\nfn main() {}\n"),
        ],
        &["`lib` is imported twice", "rename one with `as`"],
    );
}

#[test]
fn an_import_alias_cannot_be_a_reserved_name() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib as std;\nfn main() {}\n"),
        ],
        &["reserved name", "`std`"],
    );
}

#[test]
fn an_unused_import_is_allowed() {
    accepts(&[
        ("lib/mountain.toml", LIB_V1),
        ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
        ("app/mountain.toml", &app_with_lib()),
        ("app/main.mtn", "import lib;\nfn main() { println(1); }\n"),
    ]);
}

// ====================================================================================== what a dependency must be

#[test]
fn a_binary_package_cannot_be_a_dependency() {
    rejects(
        &[
            ("bin/mountain.toml", "[package]\nname = \"bin\"\nversion = \"1.0.0\"\n"),
            ("bin/main.mtn", "fn main() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "bin = { path = \"../bin\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["app/mountain.toml:", "the dependency `bin` is a binary package", "only a library (lib.mtn) can be imported"],
    );
}

#[test]
fn a_missing_dependency_directory_is_an_error_naming_the_dependency_and_line() {
    let t = rejects(
        &[("app/mountain.toml", &manifest("app", "1.0.0", "nowhere = { path = \"../nowhere\" }")), ("app/main.mtn", "fn main() {}\n")],
        &["the dependency `nowhere` points to `../nowhere`", "not an existing directory"],
    );
    assert!(t.contains("app/mountain.toml:6"), "{}", t);
}

#[test]
fn a_dependency_directory_without_a_manifest_is_an_error() {
    rejects(
        &[("plain/lib.mtn", "pub fn f() {}\n"), ("app/mountain.toml", &manifest("app", "1.0.0", "plain = { path = \"../plain\" }")), ("app/main.mtn", "fn main() {}\n")],
        &["the dependency `plain`", "has no mountain.toml"],
    );
}

#[test]
fn a_package_cannot_depend_on_itself() {
    rejects(
        &[("app/mountain.toml", &manifest("app", "1.0.0", "app = { path = \".\" }")), ("app/main.mtn", "fn main() {}\n")],
        &["lists itself as a dependency"],
    );
}

#[test]
fn the_dependency_key_must_be_the_packages_own_name() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "other = { path = \"../lib\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["the dependency is named `other` but the package in `../lib` is named `lib`"],
    );
}

#[test]
fn a_version_requirement_is_checked_against_the_dependencys_own_version() {
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "lib = { path = \"../lib\", version = \"2.0.0\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["requires version `>=2.0.0, <3.0.0`", "has version 1.2.0"],
    );
    assert!(t.contains("app/mountain.toml:"), "{}", t);
}

#[test]
fn a_satisfied_version_requirement_is_accepted() {
    accepts(&[
        ("lib/mountain.toml", LIB_V1),
        ("lib/lib.mtn", "pub fn f() {}\n"),
        ("app/mountain.toml", &manifest("app", "1.0.0", "lib = { path = \"../lib\", version = \">=1.0, <1.5\" }")),
        ("app/main.mtn", "fn main() {}\n"),
    ]);
}

#[test]
fn registry_and_git_forms_stay_gated_with_their_final_texts() {
    rejects(
        &[("app/mountain.toml", &manifest("app", "1.0.0", "net = \"1.2.0\"")), ("app/main.mtn", "fn main() {}\n")],
        &["the dependency `net`", "no registry exists yet; use `net = { path"],
    );
    rejects(
        &[("app/mountain.toml", &manifest("app", "1.0.0", "net = { git = \"https://example.invalid/net\" }")), ("app/main.mtn", "fn main() {}\n")],
        &["the dependency `net` uses `git`", "git dependencies are built in milestone M5"],
    );
}

#[test]
fn a_dependency_named_like_a_reserved_name_or_a_top_level_module_is_an_error() {
    rejects(
        &[
            ("std/mountain.toml", "[package]\nname = \"std\"\nversion = \"1.0.0\"\n"),
            ("std/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "std = { path = \"../std\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["the dependency name `std` is not allowed", "reserved name"],
    );
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
            ("app/lib/util.mtn", "pub fn g() {}\n"),
        ],
        &["clashes with the module `lib` of package `app`"],
    );
    assert!(t.contains("app/mountain.toml:"), "{}", t);
}

// ====================================================================================== the graph

#[test]
fn a_dependency_cycle_prints_the_cycle() {
    rejects(
        &[
            ("a/mountain.toml", &manifest("a", "1.0.0", "b = { path = \"../b\" }")),
            ("a/lib.mtn", "pub fn f() {}\n"),
            ("b/mountain.toml", &manifest("b", "1.0.0", "a = { path = \"../a\" }")),
            ("b/lib.mtn", "pub fn g() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "a = { path = \"../a\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["dependency cycle: a -> b -> a"],
    );
}

#[test]
fn two_edges_to_the_same_package_name_must_be_the_same_location() {
    rejects(
        &[
            ("c1/mountain.toml", "[package]\nname = \"c\"\nversion = \"1.0.0\"\n"),
            ("c1/lib.mtn", "pub fn f() {}\n"),
            ("c2/mountain.toml", "[package]\nname = \"c\"\nversion = \"1.0.0\"\n"),
            ("c2/lib.mtn", "pub fn f() {}\n"),
            ("a/mountain.toml", &manifest("a", "1.0.0", "c = { path = \"../c1\" }")),
            ("a/lib.mtn", "pub fn g() {}\n"),
            ("b/mountain.toml", &manifest("b", "1.0.0", "c = { path = \"../c2\" }")),
            ("b/lib.mtn", "pub fn h() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "a = { path = \"../a\" }\nb = { path = \"../b\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["the package `c` is required from two different places", "`a` requires `c`", "`b` requires `c`", "../c1", "../c2"],
    );
}

#[test]
fn a_dependency_with_the_name_of_the_package_being_built_is_an_error() {
    rejects(
        &[
            ("lib/mountain.toml", "[package]\nname = \"app\"\nversion = \"1.0.0\"\n"),
            ("lib/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "app = { path = \"../lib\" }")),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["lists itself as a dependency"],
    );
}

#[test]
fn a_broken_dependency_manifest_is_reported_with_its_own_file() {
    rejects(
        &[
            ("lib/mountain.toml", "[package]\nname = \"lib\"\nversion = \"nope\"\n"),
            ("lib/lib.mtn", "pub fn f() {}\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["lib/mountain.toml"],
    );
}

// ====================================================================================== every module of a dependency is checked

#[test]
fn errors_in_an_unused_module_of_a_dependency_name_the_package_and_file() {
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
            ("lib/net/client.mtn", "pub fn broken() -> i32 { return \"text\"; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() { println(lib::f()); }\n"),
        ],
        &["package `lib` (../lib) net/client.mtn", "module net::client"],
    );
    assert!(!t.contains("main.mtn:"), "{}", t);
}

#[test]
fn a_syntax_error_in_a_dependency_names_the_package_and_file() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f( {\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["package `lib` (../lib) lib.mtn"],
    );
}

#[test]
fn an_unresolved_name_inside_a_dependency_names_its_package() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return nothere::x(); }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["package `lib` (../lib) lib.mtn", "nothere"],
    );
}

// ====================================================================================== mangling and clashes

#[test]
fn equal_item_names_in_the_app_and_in_a_library_never_clash() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub struct Config { pub n: i32 }\npub fn helper() -> i32 { return 1; }\npub fn make() -> Config { return Config { n: helper() }; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nstruct Config { n: i32 }\nfn helper() -> i32 { return 100; }\nfn main() {\n    let mine = Config { n: helper() };\n    let theirs = lib::make();\n    println(mine.n);\n    println(theirs.n);\n}\n"),
        ],
        "100\n1\n",
    );
}

#[test]
fn the_same_module_name_in_two_packages_never_clashes() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return utils::u() + 1; }\n"),
            ("lib/utils.mtn", "pub fn u() -> i32 { return 10; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() { println(utils::u() + lib::f()); }\n"),
            ("app/utils.mtn", "pub fn u() -> i32 { return 1000; }\n"),
        ],
        "1011\n",
    );
}

#[test]
fn a_module_of_the_app_named_like_a_package_two_levels_down_does_not_clash() {
    // `base` is a dependency of `mid` only; the app is free to have its own module `base`
    runs(
        &[
            ("base/mountain.toml", "[package]\nname = \"base\"\nversion = \"1.0.0\"\n"),
            ("base/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
            ("mid/mountain.toml", &manifest("mid", "1.0.0", "base = { path = \"../base\" }")),
            ("mid/lib.mtn", "import base;\npub fn g() -> i32 { return base::f() + 1; }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "mid = { path = \"../mid\" }")),
            ("app/main.mtn", "import mid;\nfn main() { println(base::f() * 100 + mid::g()); }\n"),
            ("app/base.mtn", "pub fn f() -> i32 { return 7; }\n"),
        ],
        "702\n",
    );
}

#[test]
fn a_diagnostic_demangles_names_of_dependency_items() {
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub struct Cfg { pub n: i32 }\npub fn mk() -> Cfg { return Cfg { n: 1 }; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() { let x: bool = lib::mk(); }\n"),
        ],
        &["lib::Cfg"],
    );
    assert!(!t.contains("_Q"), "{}", t);
}

// ====================================================================================== visibility across packages

fn vis_lib() -> &'static str {
    "pub struct Acct { pub id: i32, hidden: i32, pub(package) inner: i32 }\n\
     impl Acct {\n    pub fn new(id: i32) -> Acct { return Acct { id: id, hidden: 1, inner: 2 }; }\n    pub fn total(borrow self) -> i32 { return self.id + self.hidden + self.inner + secret() + shared(); }\n    fn private_m(borrow self) -> i32 { return 1; }\n    pub(package) fn package_m(borrow self) -> i32 { return 2; }\n    pub fn open_m(borrow self) -> i32 { return 3; }\n}\n\
     fn secret() -> i32 { return 4; }\npub(package) fn shared() -> i32 { return 5; }\npub fn open() -> i32 { return 6; }\n"
}

fn vis_case(body: &str, needles: &[&str]) {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", vis_lib()),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", &format!("import lib;\nfn main() {{\n    let a = lib::Acct::new(1);\n    {}\n}}\n", body)),
        ],
        needles,
    );
}

#[test]
fn only_pub_items_cross_the_package_boundary() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", vis_lib()),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() {\n    let a = lib::Acct::new(1);\n    println(a.id);\n    println(a.total());\n    println(a.open_m());\n    println(lib::open());\n}\n"),
        ],
        "1\n13\n3\n6\n",
    );
}

#[test]
fn a_private_function_of_a_dependency_is_refused() {
    vis_case("println(lib::secret());", &["the function `secret` is private to the root module of package `lib`", "path `lib::secret`", "write `pub fn secret`"]);
}

#[test]
fn a_pub_package_function_of_a_dependency_is_refused() {
    vis_case("println(lib::shared());", &["the function `shared` is `pub(package)`, visible only inside package `lib`", "write `pub fn shared`", "main.mtn:"]);
}

#[test]
fn a_private_and_a_pub_package_field_of_a_dependency_are_refused() {
    vis_case("println(a.hidden);", &["the field `hidden` of the struct `Acct` is private to the root module of package `lib`", "write `pub hidden: <type>`"]);
    vis_case("println(a.inner);", &["the field `inner` of the struct `Acct` is `pub(package)`, visible only inside package `lib`", "write `pub inner: <type>`"]);
}

#[test]
fn a_struct_literal_of_a_dependency_struct_with_hidden_fields_is_refused() {
    vis_case("let b = lib::Acct { id: 1, hidden: 2, inner: 3 };", &["has private field(s) `hidden`, `inner`", "add a `pub` constructor function"]);
}

#[test]
fn a_private_and_a_pub_package_method_of_a_dependency_are_refused() {
    vis_case("println(a.private_m());", &["the method `private_m` of `Acct` is private to the root module of package `lib`"]);
    vis_case("println(a.package_m());", &["the method `package_m` of `Acct` is `pub(package)`, visible only inside package `lib`", "write `pub fn package_m`"]);
    vis_case("println(lib::Acct::package_m(borrow a));", &["the method `package_m` of `Acct` is `pub(package)`, visible only inside package `lib`"]);
}

#[test]
fn a_pub_package_item_of_the_app_is_not_visible_to_a_dependency_and_the_dependency_cannot_name_the_app() {
    // the dependency has no way to name the app at all: its paths start at its own root
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub fn f() -> i32 { return app::g(); }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\npub fn g() -> i32 { return 1; }\nfn main() {}\n"),
        ],
        &["unknown module or item `app`", "package `lib` (../lib) lib.mtn"],
    );
}

#[test]
fn a_pub_use_facade_in_lib_hides_the_real_location_but_not_the_ceiling() {
    // wider than the item: refused inside the dependency itself, naming its package
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub use inner::Hidden;\n"),
            ("lib/inner.mtn", "pub(package) struct Hidden { pub n: i32 }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["re-exports `Hidden` more widely than it is visible", "package `lib` (../lib) lib.mtn"],
    );
    // a pub(package) re-export stays inside the dependency
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub(package) use inner::Thing;\npub fn f() -> i32 { return 1; }\n"),
            ("lib/inner.mtn", "pub struct Thing { pub n: i32 }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nuse lib::Thing;\nfn main() {}\n"),
        ],
        &["`pub(package) use` declaration of the root module of package `lib`", "visible only inside its own package"],
    );
}

#[test]
fn there_are_no_transitive_imports() {
    let t = rejects(
        &[
            ("base/mountain.toml", "[package]\nname = \"base\"\nversion = \"1.0.0\"\n"),
            ("base/lib.mtn", "pub fn seed() -> i32 { return 1; }\n"),
            ("mid/mountain.toml", &manifest("mid", "1.0.0", "base = { path = \"../base\" }")),
            ("mid/lib.mtn", "import base;\npub fn value() -> i32 { return base::seed(); }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "mid = { path = \"../mid\" }")),
            ("app/main.mtn", "import mid;\nfn main() { println(base::seed()); }\n"),
        ],
        &["unknown module or item `base`"],
    );
    assert!(t.contains("main.mtn"), "{}", t);
    // and `import base;` in the app fails: base is not in the app's [dependencies]
    rejects(
        &[
            ("base/mountain.toml", "[package]\nname = \"base\"\nversion = \"1.0.0\"\n"),
            ("base/lib.mtn", "pub fn seed() -> i32 { return 1; }\n"),
            ("mid/mountain.toml", &manifest("mid", "1.0.0", "base = { path = \"../base\" }")),
            ("mid/lib.mtn", "import base;\npub fn value() -> i32 { return base::seed(); }\n"),
            ("app/mountain.toml", &manifest("app", "1.0.0", "mid = { path = \"../mid\" }")),
            ("app/main.mtn", "import mid;\nimport base;\nfn main() {}\n"),
        ],
        &["`import base;`: `base` is not listed in `[dependencies]`"],
    );
}

#[test]
fn a_dependencys_import_is_not_visible_through_its_root_module() {
    // `lib` imports `base`; the app must not reach `base` through `lib::base`
    rejects(
        &[
            ("base/mountain.toml", "[package]\nname = \"base\"\nversion = \"1.0.0\"\n"),
            ("base/lib.mtn", "pub fn seed() -> i32 { return 1; }\n"),
            ("lib/mountain.toml", &manifest("lib", "1.0.0", "base = { path = \"../base\" }")),
            ("lib/lib.mtn", "import base;\npub fn value() -> i32 { return base::seed(); }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() { println(lib::base::seed()); }\n"),
        ],
        &["only a private `use` declaration", "path `lib::base`"],
    );
}

#[test]
fn a_private_type_in_a_public_signature_is_checked_inside_dependencies_too() {
    rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "struct Hidden { n: i32 }\npub fn f(h: Hidden) -> i32 { return 1; }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "fn main() {}\n"),
        ],
        &["private type in public signature", "package `lib` (../lib) lib.mtn"],
    );
}

// ====================================================================================== orphan rule (Document 15 §8.13)

fn orphan_ws(app_main: &str) -> Vec<(String, String)> {
    vec![
        ("ft/mountain.toml".to_string(), "[package]\nname = \"ft\"\nversion = \"1.0.0\"\n".to_string()),
        ("ft/lib.mtn".to_string(), "pub trait Greet { fn hi(borrow self) -> i32; }\npub struct Thing { pub n: i32 }\npub struct Other { pub n: i32 }\nimpl Thing { pub fn n(borrow self) -> i32 { return self.n; } }\n".to_string()),
        ("app/mountain.toml".to_string(), manifest("app", "1.0.0", "ft = { path = \"../ft\" }")),
        ("app/main.mtn".to_string(), app_main.to_string()),
    ]
}

fn orphan_rejects(app_main: &str, needles: &[&str]) {
    let owned = orphan_ws(app_main);
    let files: Vec<(&str, &str)> = owned.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    rejects(&files, needles);
}

#[test]
fn orphan_foreign_trait_for_foreign_type_is_refused_naming_both() {
    orphan_rejects(
        "import ft;\nimpl ft::Greet for ft::Thing { fn hi(borrow self) -> i32 { return 1; } }\nfn main() {}\n",
        &["not allowed", "the trait `Greet` of package `ft`", "the struct `Thing` of package `ft`", "orphan rule"],
    );
}

#[test]
fn orphan_local_trait_for_foreign_type_is_allowed() {
    orphan_accept_run(
        "import ft;\ntrait Mine { fn val(borrow self) -> i32; }\nimpl Mine for ft::Thing { fn val(borrow self) -> i32 { return self.n * 2; } }\nfn main() { let t = ft::Thing { n: 21 }; println(t.val()); }\n",
        "42\n",
    );
}

fn orphan_accept_run(app_main: &str, want: &str) {
    let owned = orphan_ws(app_main);
    let files: Vec<(&str, &str)> = owned.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    runs(&files, want);
}

#[test]
fn orphan_foreign_trait_for_local_type_is_allowed() {
    orphan_accept_run(
        "import ft;\nstruct Mine { n: i32 }\nimpl ft::Greet for Mine { fn hi(borrow self) -> i32 { return self.n + 1; } }\nfn main() { let m = Mine { n: 1 }; println(m.hi()); }\n",
        "2\n",
    );
}

#[test]
fn orphan_inherent_impl_on_a_foreign_type_is_refused() {
    orphan_rejects(
        "import ft;\nimpl ft::Thing { pub fn extra(borrow self) -> i32 { return 1; } }\nfn main() {}\n",
        &["inherent `impl", "ft::Thing", "declared in package `ft`", "allowed only in the package that declares the type"],
    );
}

#[test]
fn orphan_blanket_impl_of_a_foreign_trait_is_refused() {
    orphan_rejects("import ft;\nimpl<T> ft::Greet for T { fn hi(borrow self) -> i32 { return 1; } }\nfn main() {}\n", &["orphan rule", "the trait `Greet` of package `ft`"]);
}

#[test]
fn orphan_foreign_trait_for_a_foreign_type_with_a_local_type_argument_is_allowed() {
    // the orphan rule accepts it (a type argument is local); generic impls on `Box<..>` are not built by codegen
    // yet, so only `check` is asked here
    let owned = orphan_ws("import ft;\npub struct Mine { n: i32 }\nimpl ft::Greet for Box<Mine> { fn hi(borrow self) -> i32 { return 1; } }\nfn main() {}\n");
    let files: Vec<(&str, &str)> = owned.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let w = ws(&files);
    let o = mtnc().arg("check").arg(w.app()).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn orphan_inherent_impl_in_another_module_of_the_declaring_package_is_allowed() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub struct P { pub n: i32 }\n"),
            ("lib/extra.mtn", "use P;\nimpl P { pub fn double(borrow self) -> i32 { return self.n * 2; } }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() { let p = lib::P { n: 4 }; println(p.double()); }\n"),
        ],
        "8\n",
    );
}

// ====================================================================================== lockfile (Document 15 §8.9)

fn lock_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("lib/mountain.toml", LIB_V1),
        ("lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
        ("app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n"),
        ("app/main.mtn", "import lib;\nfn main() { println(lib::f()); }\n"),
    ]
}

const LOCK_EXPECTED: &str = "# generated by mtnc; do not edit by hand\nlock-version = 1\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\nsource = \"root\"\n\n[[package]]\nname = \"lib\"\nversion = \"1.2.0\"\nsource = \"path+../lib\"\n";

#[test]
fn the_lockfile_is_written_next_to_the_root_manifest_in_the_exact_format() {
    let w = ws(&lock_files());
    assert!(!w.app().join("mountain.lock").exists());
    let o = mtnc().arg("check").arg(w.app()).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(fs::read_to_string(w.app().join("mountain.lock")).unwrap(), LOCK_EXPECTED);
    assert!(!w.dir("lib").join("mountain.lock").exists());
}

#[test]
fn the_lockfile_is_byte_identical_across_runs_and_commands_and_never_touched_when_current() {
    let w = ws(&lock_files());
    assert!(mtnc().arg("check").arg(w.app()).output().unwrap().status.success());
    let first = fs::read(w.app().join("mountain.lock")).unwrap();
    // make the file read-only: a current lock must not even be rewritten
    let mut perm = fs::metadata(w.app().join("mountain.lock")).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(w.app().join("mountain.lock"), perm).unwrap();
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(w.app()).output().unwrap();
        assert!(o.status.success(), "{}: {}", cmd, text(&o));
        assert_eq!(fs::read(w.app().join("mountain.lock")).unwrap(), first, "{}", cmd);
    }
    // a second workspace gives the same bytes
    let w2 = ws(&lock_files());
    assert!(mtnc().arg("check").arg(w2.app()).output().unwrap().status.success());
    assert_eq!(fs::read(w2.app().join("mountain.lock")).unwrap(), first);
    let mut perm = fs::metadata(w.app().join("mountain.lock")).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    fs::set_permissions(w.app().join("mountain.lock"), perm).unwrap();
}

#[test]
fn locked_succeeds_when_the_lock_is_current_and_fails_when_it_is_missing() {
    let w = ws(&lock_files());
    rejects_in(&w, &["--locked"], &["mountain.lock", "--locked forbids changing it", "the file does not exist"]);
    assert!(!w.app().join("mountain.lock").exists(), "--locked must not write the lock");
    write(&w.0, "app/mountain.lock", LOCK_EXPECTED);
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(w.app()).arg("--locked").output().unwrap();
        assert!(o.status.success(), "{}: {}", cmd, text(&o));
    }
    let o = mtnc().arg("run").arg(w.app()).arg("--locked").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "1\n");
}

#[test]
fn a_stale_lock_is_rewritten_normally_and_refused_with_locked_naming_the_entry() {
    // dependency version bump
    let w = ws(&lock_files());
    write(&w.0, "app/mountain.lock", LOCK_EXPECTED);
    write(&w.0, "lib/mountain.toml", "[package]\nname = \"lib\"\nversion = \"1.3.0\"\n");
    let t = rejects_in(&w, &["--locked"], &["`lib` is recorded as version 1.2.0 but its manifest now says 1.3.0"]);
    assert!(t.contains("without --locked"), "{}", t);
    assert_eq!(fs::read_to_string(w.app().join("mountain.lock")).unwrap(), LOCK_EXPECTED, "--locked leaves the stale lock alone");
    let o = mtnc().arg("check").arg(w.app()).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(fs::read_to_string(w.app().join("mountain.lock")).unwrap().contains("version = \"1.3.0\""));
    let o = mtnc().arg("check").arg(w.app()).arg("--locked").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn a_moved_dependency_directory_makes_the_lock_stale() {
    let w = ws(&lock_files());
    write(&w.0, "app/mountain.lock", LOCK_EXPECTED);
    // the library now lives in `lib2`
    fs::rename(w.dir("lib"), w.dir("lib2")).unwrap();
    write(&w.0, "app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib2\" }\n");
    rejects_in(&w, &["--locked"], &["`lib` is recorded with source `path+../lib` but it is now `path+../lib2`"]);
    let o = mtnc().arg("check").arg(w.app()).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(fs::read_to_string(w.app().join("mountain.lock")).unwrap().contains("path+../lib2"));
}

#[test]
fn a_removed_dependency_and_a_new_one_are_both_reported_with_locked() {
    let w = ws(&lock_files());
    write(&w.0, "app/mountain.lock", LOCK_EXPECTED);
    write(&w.0, "extra/mountain.toml", "[package]\nname = \"extra\"\nversion = \"0.1.0\"\n");
    write(&w.0, "extra/lib.mtn", "pub fn e() -> i32 { return 1; }\n");
    write(&w.0, "app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\nextra = { path = \"../extra\" }\n");
    rejects_in(&w, &["--locked"], &["`extra` 0.1.0 (path+../extra) is not recorded"]);
    // and the other way round
    let w = ws(&lock_files());
    write(&w.0, "app/mountain.lock", &LOCK_EXPECTED.replace("[[package]]\nname = \"lib\"", "[[package]]\nname = \"gone\"\nversion = \"1.0.0\"\nsource = \"path+../gone\"\n\n[[package]]\nname = \"lib\""));
    rejects_in(&w, &["--locked"], &["`gone` 1.0.0 is recorded but no longer used"]);
}

#[test]
fn a_broken_lock_file_is_stale_not_silently_accepted() {
    let w = ws(&lock_files());
    write(&w.0, "app/mountain.lock", "this is not a lock file\n");
    rejects_in(&w, &["--locked"], &["it is not a valid lock file"]);
    let o = mtnc().arg("check").arg(w.app()).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(fs::read_to_string(w.app().join("mountain.lock")).unwrap(), LOCK_EXPECTED);
}

#[test]
fn the_lock_lists_every_package_of_a_chain_sorted_by_name_with_root_relative_sources() {
    let w = ws(&[
        ("zeta/mountain.toml", "[package]\nname = \"zeta\"\nversion = \"3.0.0\"\n"),
        ("zeta/lib.mtn", "pub fn z() -> i32 { return 3; }\n"),
        ("alpha/mountain.toml", &manifest("alpha", "2.0.0", "zeta = { path = \"../zeta\" }")),
        ("alpha/lib.mtn", "import zeta;\npub fn a() -> i32 { return zeta::z(); }\n"),
        ("app/mountain.toml", &manifest("app", "1.0.0", "alpha = { path = \"../alpha\" }")),
        ("app/main.mtn", "import alpha;\nfn main() { println(alpha::a()); }\n"),
    ]);
    assert!(mtnc().arg("check").arg(w.app()).output().unwrap().status.success());
    let lock = fs::read_to_string(w.app().join("mountain.lock")).unwrap();
    let names: Vec<&str> = lock.lines().filter(|l| l.starts_with("name = ")).collect();
    assert_eq!(names, vec!["name = \"alpha\"", "name = \"app\"", "name = \"zeta\""]);
    assert!(lock.contains("source = \"path+../zeta\""), "{}", lock);
    assert!(lock.contains("source = \"path+../alpha\""), "{}", lock);
}

#[test]
fn a_package_without_dependencies_gets_no_lock_file() {
    let w = ws(&[("app/mountain.toml", &manifest("app", "1.0.0", "")), ("app/main.mtn", "fn main() { println(1); }\n")]);
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(w.app()).output().unwrap();
        assert!(o.status.success(), "{}: {}", cmd, text(&o));
    }
    assert!(!w.app().join("mountain.lock").exists());
    let o = mtnc().arg("check").arg(w.app()).arg("--locked").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

// ====================================================================================== register 106: method resolution vs visibility

#[test]
fn a_private_inherent_method_and_a_trait_method_of_the_same_name_follow_what_the_type_checker_resolves() {
    // `m` is a private inherent method of `T` (lib.mtn) and a trait method of `Tr` implemented by `T`. The type
    // checker resolves `t.m()` on a `T` to the inherent method (inherent before trait), so the call from another
    // package is refused; through `dyn Tr` the call resolves to the trait method and is allowed; inside lib.mtn
    // the inherent method is visible.
    let lib = "pub trait Tr { fn m(borrow self) -> i32; }\npub struct T { pub n: i32 }\nimpl T { fn m(borrow self) -> i32 { return 1; } }\nimpl Tr for T { fn m(borrow self) -> i32 { return 2; } }\npub fn inside(t: borrow T) -> i32 { return t.m(); }\npub fn boxed() -> Box<dyn Tr> { return Box::new(T { n: 0 }); }\n";
    let t = rejects(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", lib),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() {\n    let t = lib::T { n: 0 };\n    println(t.m());\n}\n"),
        ],
        &["the method `m` of `T` is private to the root module of package `lib`", "write `pub fn m`"],
    );
    assert!(t.contains("main.mtn:"), "{}", t);
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", lib),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() {\n    let t = lib::T { n: 0 };\n    println(lib::inside(borrow t));\n    let d = lib::boxed();\n    println(d.m());\n}\n"),
        ],
        "1\n2\n",
    );
}

// ====================================================================================== more programs

#[test]
fn enums_statics_consts_actors_and_a_library_main_cross_the_package_boundary() {
    runs(
        &[
            ("lib/mountain.toml", "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n"),
            (
                "lib/lib.mtn",
                "pub fn main() -> i32 { return 99; }\npub enum Shape { Circle(i32), Rect(i32, i32) }\npub fn area(s: Shape) -> i32 { match s { Shape::Circle(r) => 3 * r * r, Shape::Rect(w, h) => w * h } }\npub static LIMIT: i32 = 12;\npub const SCALE: i32 = 3;\npub actor Counter {\n    state total: i32 = 0;\n    on add(n: i32) { self.total = self.total + n; }\n    on show() { println(self.total); }\n}\n",
            ),
            ("app/mountain.toml", &app_with_lib()),
            (
                "app/main.mtn",
                "import lib;\nuse lib::Shape;\nfn main() {\n    println(lib::main());\n    println(lib::area(Shape::Rect(3, 4)) + lib::area(lib::Shape::Circle(2)));\n    println(lib::LIMIT * lib::SCALE);\n    let c = lib::Counter::spawn();\n    c.send(lib::Counter::add(5));\n    c.send(lib::Counter::show());\n}\n",
            ),
        ],
        "99\n24\n36\n5\n",
    );
}

#[test]
fn drop_types_of_a_dependency_run_their_drop_in_the_application() {
    runs(
        &[
            ("lib/mountain.toml", LIB_V1),
            ("lib/lib.mtn", "pub struct Guard { pub id: i32 }\nimpl Drop for Guard { fn drop(borrow mut self) { print(\"drop \"); println(self.id); } }\n"),
            ("app/mountain.toml", &app_with_lib()),
            ("app/main.mtn", "import lib;\nfn main() {\n    let a = lib::Guard { id: 1 };\n    {\n        let b = lib::Guard { id: 2 };\n    }\n    println(0);\n}\n"),
        ],
        "drop 2\n0\ndrop 1\n",
    );
}

#[test]
fn check_on_a_directory_walks_a_library_and_its_dependent_without_double_reports() {
    let w = ws(&[
        ("top/lib/mountain.toml", LIB_V1),
        ("top/lib/lib.mtn", "pub fn f() -> i32 { return 1; }\n"),
        ("top/app/mountain.toml", &manifest("app", "0.1.0", "lib = { path = \"../lib\" }")),
        ("top/app/main.mtn", "import lib;\nfn main() { println(lib::f()); }\n"),
        ("top/loose.mtn", "fn main() {}\n"),
    ]);
    let o = mtnc().arg("check").arg(w.0.join("top")).output().unwrap();
    let all = text(&o);
    assert!(o.status.success(), "{}", all);
    assert!(all.contains("checked 2 package(s) and 1 file(s), 0 errors"), "{}", all);
    // a broken library below the directory is reported once for itself and once through its dependent
    write(&w.0, "top/lib/lib.mtn", "pub fn f() -> i32 { return true; }\n");
    let o = mtnc().arg("check").arg(w.0.join("top")).output().unwrap();
    let all = text(&o);
    assert!(!o.status.success(), "{}", all);
    assert!(all.contains("2 of 3 unit(s) have errors"), "{}", all);
}
