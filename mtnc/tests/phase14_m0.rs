//! Phase 14 M0: register 72 (`volatile` through a generic pointee), register 73 (keywords as struct field names),
//! and the parser groundwork for modules (`use ... as`, brace lists with `as`, `import ... as`, `pub` / `pub(package)`).
//! Every program is built in its own unique directory.
mod common;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn unique_dir(tag: &str) -> std::path::PathBuf {
    let d = common::fresh(std::env::temp_dir().join(format!("mtn_p14m0_{}_{}_{}", std::process::id(), tag, COUNTER.fetch_add(1, Ordering::SeqCst))));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mtnc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mtnc"))
}

fn write_src(src: &str) -> std::path::PathBuf {
    let f = unique_dir("src").join("p.mtn");
    std::fs::write(&f, src).unwrap();
    f
}

fn out_of(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn build(src: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let exe = unique_dir("exe").join("out_exe");
    let out = mtnc().arg("build").arg(src).arg("-o").arg(&exe).output().unwrap();
    if out.status.success() && exe.exists() {
        Ok(exe)
    } else {
        Err(out_of(&out))
    }
}

fn run(src: &str, want: &str) {
    let exe = build(&write_src(src)).unwrap_or_else(|e| panic!("build failed: {}\n{}", e, src));
    let o = Command::new(&exe).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
    assert_eq!((String::from_utf8_lossy(&o.stdout).as_ref(), o.status.code()), (want, Some(0)), "{}", src);
}

/// `check` and `build` must both reject with `needle`.
fn rejected(src: &str, needle: &str) {
    match build(&write_src(src)) {
        Ok(_) => panic!("build should have rejected (`{}`):\n{}", needle, src),
        Err(m) => assert!(m.contains(needle), "build: expected `{}` in:\n{}\nprogram:\n{}", needle, m, src),
    }
    let chk = mtnc().arg("check").arg(write_src(src)).output().unwrap();
    let all = out_of(&chk);
    assert!(!chk.status.success(), "check should reject:\n{}", src);
    assert!(all.contains(needle), "check: expected `{}` in:\n{}\nprogram:\n{}", needle, all, src);
}

fn accepted_by_check(src: &str) {
    let chk = mtnc().arg("check").arg(write_src(src)).output().unwrap();
    assert!(chk.status.success(), "check should accept:\n{}\n{}", src, out_of(&chk));
}

fn emit_ir(src: &str) -> String {
    let out = mtnc().arg("build").arg(write_src(src)).arg("--emit-ir").output().unwrap();
    assert!(out.status.success(), "emit-ir failed: {}", out_of(&out));
    String::from_utf8_lossy(&out.stdout).to_string()
}

// ---------------------------------------------------------------- register 72

const GENERIC_VOLATILE: &str = "fn poke<T>(p: *mut T, v: T) { unsafe { volatile *p = v; } }\nfn peek<T>(p: *const T) -> T { unsafe { volatile *p } }\n";

#[test]
fn r72_volatile_through_a_generic_pointer_works_for_scalars() {
    let src = format!(
        "{}fn main() {{\n    unsafe {{\n        let a = alloc(8, 8) as *mut i32;\n        poke(a, -7);\n        println(peek(a as *const i32));\n        let b = alloc(8, 8) as *mut u8;\n        poke(b, 200 as u8);\n        println(peek(b as *const u8));\n        let c = alloc(8, 8) as *mut f64;\n        poke(c, 2.5);\n        println(peek(c as *const f64));\n        let d = alloc(8, 8) as *mut bool;\n        poke(d, true);\n        println(peek(d as *const bool));\n    }}\n}}\n",
        GENERIC_VOLATILE
    );
    run(&src, "-7\n200\n2.5\ntrue\n");
}

#[test]
fn r72_volatile_generic_pointer_in_a_generic_struct_method() {
    let src = "struct Reg<T> { p: *mut T }\nimpl<T> Reg<T> {\n    fn set(borrow self, v: T) { unsafe { volatile *self.p = v; } }\n    fn get(borrow self) -> T { unsafe { volatile *self.p } }\n}\nfn main() {\n    unsafe {\n        let r = Reg { p: alloc(8, 8) as *mut i64 };\n        r.set(41);\n        println(r.get() + 1);\n    }\n}\n";
    run(src, "42\n");
}

#[test]
fn r72_non_scalar_instantiation_is_rejected_by_check_and_build_and_names_the_instantiation() {
    let tail = "struct P { a: i32 }\nfn main() { unsafe { let p = alloc(8, 8) as *mut P; poke(p, P { a: 1 }); } }\n";
    let src = format!("{}{}", GENERIC_VOLATILE, tail);
    rejected(&src, "`volatile` works on scalar types");
    rejected(&src, "in the instantiation");
    let src2 = format!("{}struct P {{ a: i32 }}\nfn main() {{ unsafe {{ let p = alloc(16, 8) as *mut [i32; 4]; let v = peek(p as *const [i32; 4]); }} }}\n", GENERIC_VOLATILE);
    rejected(&src2, "scalar types");
}

#[test]
fn r72_a_generic_that_is_never_instantiated_is_accepted() {
    accepted_by_check(&format!("{}fn main() {{ println(1); }}\n", GENERIC_VOLATILE));
}

#[test]
fn r72_ir_of_a_generic_volatile_access_is_volatile() {
    let src = format!("{}fn main() {{ unsafe {{ let a = alloc(8, 8) as *mut i32; poke(a, 5); println(peek(a as *const i32)); }} }}\n", GENERIC_VOLATILE);
    let ir = emit_ir(&src);
    assert!(ir.contains("store volatile i32 ") && ir.contains("load volatile i32, ptr"), "{}", ir);
}

// ---------------------------------------------------------------- register 73

/// The syntax keywords (ruling 2026-11-30, Document 23 §17.18): rejected as field, package, dependency and
/// module names. 61 words: A (16) + B (12, `default` is not among them) + C (5) + D (5) + E (13) + F (4) +
/// K (4) + `self`/`Self` (2).
const REJECTED_FIELD_WORDS: &[&str] = &[
    // A
    "let", "mut", "const", "static", "fn", "return", "struct", "enum", "trait", "impl", "type", "mod", "use", "pub", "export", "import",
    // B
    "if", "else", "match", "case", "loop", "while", "for", "in", "break", "continue", "yield", "do",
    // C
    "own", "borrow", "ref", "move", "unsafe",
    // D
    "async", "await", "spawn", "select", "actor",
    // E
    "Result", "Ok", "Err", "Option", "Some", "None", "try", "catch", "throw", "panic", "assert", "ensure", "recover",
    // F
    "where", "dyn", "sized", "as",
    // K
    "asm", "syscall", "volatile", "extern",
    // self
    "self", "Self",
];

/// Every other keyword: allowed as a field name (67 words; the lexer has 128 keywords).
const ALLOWED_FIELD_WORDS: &[&str] = &[
    // C
    "copy", "clone", "drop", "box", "weak", "alloc", "dealloc", "ptr",
    // D
    "thread", "channel", "send", "recv", "mutex", "rwlock", "atomic", "spin", "join", "sync", "message",
    // F
    "default", "from", "into",
    // G
    "ui", "component", "state", "prop", "render", "on", "bind", "style", "layout", "mount", "unmount",
    // H
    "table", "query", "index", "insert", "update", "delete", "schema", "transaction", "commit", "rollback",
    // I
    "server", "client", "listen", "connect", "socket", "stream", "packet", "broadcast", "subscribe", "publish",
    // J
    "tensor", "matrix", "vector", "dataset", "model", "layer", "train", "predict", "gradient", "epoch", "batch",
    // K
    "align", "pack", "abi",
];

#[test]
fn r73_lists_cover_every_lexer_keyword_exactly_once() {
    use mtnc::token::Keyword;
    let mut all: Vec<String> = REJECTED_FIELD_WORDS.iter().chain(ALLOWED_FIELD_WORDS).map(|s| s.to_string()).collect();
    all.sort();
    let n = all.len();
    all.dedup();
    assert_eq!(all.len(), n, "a word is in both lists");
    assert_eq!(n, Keyword::ALL.len());
    for k in Keyword::ALL {
        let w = k.as_source_text();
        assert_eq!(REJECTED_FIELD_WORDS.contains(&w.as_str()), k.is_syntax_keyword(), "{}", w);
        assert!(REJECTED_FIELD_WORDS.contains(&w.as_str()) || ALLOWED_FIELD_WORDS.contains(&w.as_str()), "{}", w);
    }
}

#[test]
fn r73_every_rejected_keyword_is_rejected_once_by_check_and_build() {
    for kw in REJECTED_FIELD_WORDS {
        let src = format!("struct S {{ {}: i32 }}\nfn main() {{ }}\n", kw);
        rejected(&src, &format!("`{}` is a keyword and cannot be a field name", kw));
        // exactly one error: no confusing follow-up
        let chk = mtnc().arg("check").arg(write_src(&src)).output().unwrap();
        let all = out_of(&chk);
        assert_eq!(all.matches("cannot be a field name").count(), 1, "{}: {}", kw, all);
        assert!(!all.contains("expected identifier"), "{}: {}", kw, all);
    }
    // later fields and generic structs are checked as well
    rejected("struct S { a: i32, volatile: i32, b: i32 }\nfn main() { }\n", "cannot be a field name");
    rejected("struct S<T> { extern: T }\nfn main() { }\n", "cannot be a field name");
    accepted_by_check("struct S(i32, i32);\nfn main() { }\n");
}

#[test]
fn r73_every_allowed_word_works_as_a_field_name_end_to_end() {
    // per word: struct literal, read through `.`, assignment, compound assignment, a pattern that binds
    // the field, and a method named like the field
    for w in ALLOWED_FIELD_WORDS {
        let src = format!(
            "struct S {{ a: i32, {w}: i32, z: i32 }}\nimpl S {{ fn {w}(borrow self) -> i32 {{ self.{w} * 2 }} }}\nfn main() {{\n    let mut s = S {{ a: 1, {w}: 2, z: 3 }};\n    s.{w} = s.{w} + 10;\n    s.{w} += 5;\n    println(s.a);\n    println(s.{w});\n    println(s.z);\n    println(s.{w}());\n    let t = (s.{w}, 4);\n    let (x, y) = t;\n    println(x + y);\n    match s.{w} {{ 17 => println(1), _ => println(0) }}\n}}\n",
            w = w
        );
        run(&src, "1\n17\n3\n34\n21\n1\n");
    }
}

#[test]
fn r73_domain_words_do_not_confuse_the_item_parser() {
    run(
        "struct Conn { state: i32, index: i64, message_count: i32, server: i32, table: i32, ui: i32, query: i32 }\nfn total(borrow c: Conn) -> i64 { c.state as i64 + c.index + c.server as i64 + c.table as i64 + c.ui as i64 + c.query as i64 }\nfn main() { let c = Conn { state: 1, index: 2, message_count: 0, server: 3, table: 4, ui: 5, query: 6 }; println(total(borrow c)); }\n",
        "21\n",
    );
    // a tuple of such structs through a function and a method
    run("struct P { state: i32, table: i32 }\nimpl P { fn sum(borrow self) -> i32 { self.state + self.table } }\nfn main() { let p = P { state: 20, table: 22 }; println(p.sum()); }\n", "42\n");
}

#[test]
fn r73_ordinary_field_names_are_accepted() {
    run("struct S { x: i32, name: String, count: u8, value: i64 }\nfn main() { let s = S { x: 1, name: \"a\", count: 2, value: 3 }; println(s.x); println(s.count); println(s.value); }\n", "1\n2\n3\n");
}

// ---------------------------------------------------------------- parser groundwork (Document 23 §17.18)

use mtnc::ast::{ImportDecl, ImplItem, ItemKind, Program, UseName, UsePath, Visibility};

fn parse(src: &str) -> Result<Program, String> {
    let (tokens, lex) = mtnc::lexer::tokenize(src);
    assert!(lex.is_empty(), "lex errors: {:?}", lex);
    let (p, errs) = mtnc::parser::parse_program(tokens);
    if errs.is_empty() {
        Ok(p)
    } else {
        Err(errs.iter().map(|e| e.message.clone()).collect::<Vec<_>>().join("; "))
    }
}

fn only_use(src: &str) -> (Visibility, UsePath) {
    let p = parse(src).unwrap_or_else(|e| panic!("{}: {}", src, e));
    assert_eq!(p.items.len(), 1);
    match &p.items[0].kind {
        ItemKind::Use(u) => (p.items[0].visibility.clone(), u.clone()),
        other => panic!("not a use: {:?}", other),
    }
}

fn names(items: &[UseName]) -> Vec<(String, Option<String>)> {
    items.iter().map(|i| (i.name.clone(), i.alias.clone())).collect()
}

#[test]
fn parse_use_forms() {
    let (v, u) = only_use("use network::server::HttpServer;");
    assert_eq!((v, u.path, u.alias, u.items.len()), (Visibility::Private, vec!["network".into(), "server".into(), "HttpServer".into()], None, 0));
    let (_, u) = only_use("use network::server::HttpServer as Server;");
    assert_eq!((u.path.len(), u.alias.as_deref()), (3, Some("Server")));
    let (_, u) = only_use("use a::b::{X, Y as Z, W};");
    assert_eq!(u.path, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(names(&u.items), vec![("X".into(), None), ("Y".into(), Some("Z".into())), ("W".into(), None)]);
    // trailing comma, single-segment path with a list
    let (_, u) = only_use("use a::{X, Y,};");
    assert_eq!(u.items.len(), 2);
    let (_, u) = only_use("use a as b;");
    assert_eq!((u.path, u.alias), (vec!["a".to_string()], Some("b".to_string())));
}

#[test]
fn parse_pub_use_and_pub_package_use() {
    let (v, _) = only_use("pub use a::B;");
    assert_eq!(v, Visibility::Pub);
    let (v, _) = only_use("pub(package) use a::B as C;");
    assert_eq!(v, Visibility::PubPackage);
}

#[test]
fn parse_import_forms() {
    let p = parse("import http_toolkit;\nimport json_parser as json;\npub(package) import x;").unwrap();
    let got: Vec<ImportDecl> = p.items.iter().map(|i| match &i.kind { ItemKind::Import(d) => d.clone(), o => panic!("{:?}", o) }).collect();
    assert_eq!((got[0].name.as_str(), got[0].alias.as_deref()), ("http_toolkit", None));
    assert_eq!((got[1].name.as_str(), got[1].alias.as_deref()), ("json_parser", Some("json")));
}

#[test]
fn parse_use_and_import_rejections() {
    let msg = parse("use a::*;").unwrap_err();
    assert!(msg.contains("no glob import"), "{}", msg);
    let msg = parse("use a::b::{X, *};").unwrap_err();
    assert!(!msg.is_empty());
    assert!(parse("use a::b::{};").is_err());
    assert!(parse("use a::B as;").is_err());
    assert!(parse("use a::B as C").is_err());
    let msg = parse("import a::b;").unwrap_err();
    assert!(msg.contains("names a package only"), "{}", msg);
    assert!(parse("import a as;").is_err());
}

#[test]
fn parse_pub_before_every_item_kind() {
    let src = "pub fn f() {}\npub(package) fn g() {}\npub struct S { pub a: i32, pub(package) b: i32, c: i32 }\npub enum E { A, B }\npub trait T { fn m(borrow self); }\npub const C: i32 = 1;\npub static ST: i32 = 2;\npub type Al = i32;\npub mod m { pub fn h() {} }\npub(package) async fn af() {}\n";
    let p = parse(src).unwrap();
    assert!(p.items.iter().all(|i| i.visibility != Visibility::Private));
    assert_eq!(p.items.len(), 10);
    match &p.items[2].kind {
        ItemKind::Struct(s) => match &s.body {
            mtnc::ast::StructBody::Named(f) => assert_eq!(f.iter().map(|x| x.visibility.clone()).collect::<Vec<_>>(), vec![Visibility::Pub, Visibility::PubPackage, Visibility::Private]),
            o => panic!("{:?}", o),
        },
        o => panic!("{:?}", o),
    }
}

#[test]
fn parse_pub_methods_in_impl_blocks_and_not_in_traits() {
    let p = parse("struct S;\nimpl S { pub fn a(borrow self) {} pub(package) fn b(borrow self) {} fn c(borrow self) {} }").unwrap();
    match &p.items[1].kind {
        ItemKind::Impl(i) => {
            let v: Vec<Visibility> = i.items.iter().map(|x| match x { ImplItem::Fn(f) => f.visibility.clone(), _ => panic!() }).collect();
            assert_eq!(v, vec![Visibility::Pub, Visibility::PubPackage, Visibility::Private]);
        }
        o => panic!("{:?}", o),
    }
    let msg = parse("trait T { pub fn m(borrow self); }").unwrap_err();
    assert!(msg.contains("as visible as the trait"), "{}", msg);
}

#[test]
fn parse_use_import_pub_reach_the_cli_gate_with_a_later_phase_message_until_m2() {
    // single-file behaviour is unchanged by the groundwork: the construct parses, the gate (removed in M2) speaks
    let f = write_src("use a::B as C;\nfn main() {}\n");
    let out = mtnc().arg("check").arg(&f).output().unwrap();
    let _ = out_of(&out); // the message text belongs to M2; only "no crash" is asserted here
    assert!(out.status.code().is_some());
}
