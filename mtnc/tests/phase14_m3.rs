//! Phase 14 M3: visibility (Document 15 §8.5). Each rule is tested through `mtnc check` AND `mtnc build`.
//! Every package is built in its own unique temp directory (pid + counter) that is removed afterwards.
mod common;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Tree(PathBuf);

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const MANIFEST: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

fn tree(files: &[(&str, &str)]) -> Tree {
    let d = common::fresh(std::env::temp_dir().join(format!("mtn_p14m3_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))));
    fs::create_dir_all(&d).unwrap();
    let t = Tree(d);
    if !files.iter().any(|(n, _)| *n == "mountain.toml") {
        write(&t.0, "mountain.toml", MANIFEST);
    }
    for (n, text) in files {
        write(&t.0, n, text);
    }
    t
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

/// `mtnc run <dir>`: (stdout of the program, exit success)
fn run_dir(t: &Tree) -> (String, bool, String) {
    let o = mtnc().arg("run").arg(&t.0).output().unwrap();
    (String::from_utf8_lossy(&o.stdout).to_string(), o.status.success(), text(&o))
}

/// Builds and runs; the output must be exactly `want`.
fn runs(files: &[(&str, &str)], want: &str) {
    let t = tree(files);
    let (out, ok, all) = run_dir(&t);
    assert!(ok, "run failed:\n{}\nfiles: {:?}", all, files.iter().map(|f| f.0).collect::<Vec<_>>());
    assert_eq!(out, want, "files: {:?}", files.iter().map(|f| f.0).collect::<Vec<_>>());
}

/// `mtnc check` and `mtnc build` must both fail and mention every needle.
fn rejects(files: &[(&str, &str)], needles: &[&str]) -> String {
    let t = tree(files);
    let mut first = String::new();
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(&t.0).output().unwrap();
        let all = text(&o).replace(t.0.to_str().unwrap(), "<pkg>");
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

// ====================================================================================== helpers

/// `check` and `build` must both succeed.
fn accepts(files: &[(&str, &str)]) {
    let t = tree(files);
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(&t.0).output().unwrap();
        assert!(o.status.success(), "{} should succeed:\n{}", cmd, text(&o));
    }
}

fn m(files: &[(&str, &str)], needles: &[&str]) -> String {
    rejects(files, needles)
}

// ====================================================================================== the private/pub rule on items

#[test]
fn private_function_of_a_sibling_module_is_refused() {
    let msg = m(
        &[("main.mtn", "use user::secret;\nfn main() { println(secret()); }\n"), ("user.mtn", "fn secret() -> i32 { 1 }\n")],
        &["function `secret` is private to module `user`", "root module", "pub fn secret", "pub(package) fn secret", "main.mtn:1:1"],
    );
    assert!(!msg.contains("_M"), "{}", msg);
}

#[test]
fn private_item_kinds_are_all_refused_by_path() {
    // one program per kind, each naming the item through a full path in a type or expression position
    let cases: &[(&str, &str, &str, &str)] = &[
        ("struct", "struct S { pub v: i32 }\npub fn ok() -> i32 { 1 }\n", "fn main() { let s: a::S = a::S { v: 1 }; println(s.v); }\n", "struct `S` is private to module `a`"),
        ("enum", "enum E { A, B }\npub fn ok() -> i32 { 1 }\n", "fn main() { let e = a::E::A; match e { a::E::A => println(1), a::E::B => println(2) } }\n", "enum `E` is private to module `a`"),
        ("trait", "trait T { fn f(borrow self) -> i32; }\npub fn ok() -> i32 { 1 }\n", "fn g<X: a::T>(x: X) -> i32 { x.f() }\nfn main() { println(1); }\n", "trait `T` is private to module `a`"),
        ("const", "const K: i32 = 5;\npub fn ok() -> i32 { 1 }\n", "fn main() { println(a::K); }\n", "constant `K` is private to module `a`"),
        ("static", "static G: i32 = 5;\npub fn ok() -> i32 { 1 }\n", "fn main() { println(a::G); }\n", "static `G` is private to module `a`"),
        ("type alias", "type Id = i32;\npub fn ok() -> i32 { 1 }\n", "fn main() { let x: a::Id = 3; println(x); }\n", "type alias `Id` is private to module `a`"),
    ];
    for (kind, a, main, needle) in cases {
        let msg = m(&[("main.mtn", main), ("a.mtn", a)], &[needle, "(Document 15 §8.5)"]);
        assert!(msg.contains(&format!("pub {}", if *kind == "type alias" { "type" } else { kind })) || msg.contains("`pub "), "{}: no pub advice in {}", kind, msg);
    }
}

#[test]
fn private_item_through_use_names_the_use_line() {
    let msg = m(
        &[("main.mtn", "fn base() -> i32 { 1 }\nuse a::hidden;\nfn main() { println(hidden()); }\n"), ("a.mtn", "fn hidden() -> i32 { 2 }\n")],
        &["main.mtn:2:1", "function `hidden` is private to module `a`"],
    );
    // the declaration is reported where it is written
    assert!(msg.contains("declared in a.mtn:1:1"), "{}", msg);
}

#[test]
fn private_inline_mod_is_refused() {
    m(
        &[("main.mtn", "use a::inner::f;\nfn main() { println(f()); }\n"), ("a.mtn", "mod inner { pub fn f() -> i32 { 1 } }\n")],
        &["module `inner` is private to module `a`", "pub mod inner"],
    );
}

#[test]
fn path_through_a_private_module_is_refused_even_if_the_item_is_pub() {
    let msg = m(
        &[("main.mtn", "fn main() { println(a::inner::deep::f()); }\n"), ("a.mtn", "mod inner { pub mod deep { pub fn f() -> i32 { 1 } } }\n")],
        &["module `inner` is private to module `a`"],
    );
    // only the module on the way is wrong: exactly one error
    assert_eq!(msg.matches("error:").count(), 1, "{}", msg);
}

#[test]
fn a_plain_use_is_private_to_its_module() {
    let msg = m(
        &[
            ("main.mtn", "use a::X;\nfn main() { let x: X = X { v: 1 }; println(x.v); }\n"),
            ("a.mtn", "use b::X;\npub fn f() -> i32 { 1 }\n"),
            ("b.mtn", "pub struct X { pub v: i32 }\n"),
        ],
        &["`X` is only a private `use` declaration of module `a`", "pub use"],
    );
    assert!(msg.contains("main.mtn:1:1"), "{}", msg);
}

#[test]
fn pub_use_may_not_be_wider_than_the_item() {
    let msg = m(
        &[
            ("main.mtn", "use a::X;\nfn main() { println(1); }\n"),
            ("a.mtn", "pub use b::X;\n"),
            ("b.mtn", "pub(package) struct X { pub v: i32 }\n"),
        ],
        &["`pub use b::X` re-exports `X` more widely than it is visible", "pub(package) use b::X", "a.mtn:1:1"],
    );
    assert!(msg.contains("module a"), "{}", msg);
    // a `pub(package) use` of a private item
    m(
        &[("main.mtn", "mod a { struct P { v: i32 }\n pub(package) use a::P as Q; }\nfn main() {}\n")],
        &["re-exports", "is only private"],
    );
}

#[test]
fn pub_use_chain_of_re_exports_works() {
    runs(
        &[
            ("main.mtn", "use facade::Thing;\nuse facade::make;\nfn main() { let t: Thing = make(3); println(t.v); }\n"),
            ("facade.mtn", "pub use api::Thing;\npub use api::make;\n"),
            ("api.mtn", "pub use inner::deep::Thing;\npub use inner::deep::make;\n"),
            ("inner/deep.mtn", "pub struct Thing { pub v: i32 }\npub fn make(v: i32) -> Thing { Thing { v: v + 1 } }\n"),
        ],
        "4\n",
    );
}

#[test]
fn pub_package_is_visible_inside_the_package() {
    runs(
        &[
            ("main.mtn", "use util::helper;\nuse util::Shape;\nfn main() { let s = Shape { side: 3 }; println(helper(s.side)); }\n"),
            ("util.mtn", "pub(package) fn helper(x: i32) -> i32 { x * 7 }\npub(package) struct Shape { pub(package) side: i32 }\n"),
        ],
        "21\n",
    );
}

#[test]
fn private_is_visible_in_descendants_but_not_in_siblings_or_ancestors() {
    // descendant: network/server.mtn sees the private items of network.mtn; root items are seen everywhere
    runs(
        &[
            ("main.mtn", "fn rootHelper() -> i32 { 100 }\nfn main() { println(network::server::run()); println(network::ping()); }\n"),
            ("network.mtn", "fn netPrivate() -> i32 { 20 }\npub fn ping() -> i32 { netPrivate() + 1 }\n"),
            ("network/server.mtn", "pub fn run() -> i32 { network::netPrivate() + rootHelper() }\n"),
        ],
        "120\n21\n",
    );
    // sibling: user.mtn's private item is invisible to network/server.mtn
    m(
        &[
            ("main.mtn", "fn main() { println(network::server::run()); }\n"),
            ("user.mtn", "fn secret() -> i32 { 1 }\n"),
            ("network/server.mtn", "pub fn run() -> i32 { user::secret() }\n"),
        ],
        &["function `secret` is private to module `user`", "module `network::server` cannot use it", "network/server.mtn"],
    );
    // ancestor: a child's private item is invisible to its parent
    m(
        &[
            ("main.mtn", "fn main() { println(network::run()); }\n"),
            ("network.mtn", "pub fn run() -> i32 { sub::inner() }\n"),
            ("network/sub.mtn", "fn inner() -> i32 { 1 }\n"),
        ],
        &["function `inner` is private to module `network::sub`", "module `network` cannot use it"],
    );
}

#[test]
fn inline_modules_see_their_ancestors_privates_but_not_siblings() {
    runs(
        &[("main.mtn", "fn top() -> i32 { 1 }\nmod a { fn pa() -> i32 { 10 }\n mod b { pub fn go() -> i32 { pa() + top() } }\n pub fn all() -> i32 { b::go() } }\nfn main() { println(a::all()); }\n")],
        "11\n",
    );
    m(
        &[("main.mtn", "mod a { fn pa() -> i32 { 10 } }\nmod b { pub fn go() -> i32 { a::pa() } }\nfn main() { println(b::go()); }\n")],
        &["function `pa` is private to module `a`", "module `b` cannot use it"],
    );
}

// ====================================================================================== struct fields

const GEOM: &str = "pub struct Point { x: i32, pub y: i32 }\npub fn origin() -> Point { Point { x: 0, y: 0 } }\n";

#[test]
fn private_field_read_is_refused() {
    let msg = m(
        &[("main.mtn", "use geom::origin;\nfn main() { let p = origin(); println(p.x); }\n"), ("geom.mtn", GEOM)],
        &["the field `x` of the struct `Point` is private to module `geom`", "root module cannot read or write it", "pub x: <type>", "main.mtn:2:"],
    );
    assert!(msg.contains("geom.mtn"), "{}", msg);
}

#[test]
fn private_field_write_compound_assign_and_borrow_are_refused() {
    for body in [
        "let mut p = origin(); p.x = 5; println(p.y);",
        "let mut p = origin(); p.x += 5; println(p.y);",
        "let p = origin(); let r = borrow p.x; println(r);",
        "let p = origin(); let q = p.x + 1; println(q);",
        "let p = origin(); println(p.x);",
    ] {
        m(
            &[("main.mtn", &format!("use geom::origin;\nfn main() {{ {} }}\n", body)), ("geom.mtn", GEOM)],
            &["field `x` of the struct `Point` is private"],
        );
    }
}

#[test]
fn private_field_through_references_and_boxes_is_refused() {
    m(
        &[
            ("main.mtn", "use geom::origin;\nfn read(borrow p: geom::Point) -> i32 { p.x }\nfn main() { let p = origin(); println(read(borrow p)); }\n"),
            ("geom.mtn", GEOM),
        ],
        &["field `x`"],
    );
    m(
        &[
            ("main.mtn", "use geom::origin;\nfn main() { let b = Box::new(origin()); println(b.x); }\n"),
            ("geom.mtn", GEOM),
        ],
        &["field `x`"],
    );
}

#[test]
fn pub_field_and_own_module_access_work() {
    runs(
        &[
            ("main.mtn", "use geom::origin;\nfn main() { let mut p = origin(); p.y = 4; println(p.y); println(geom::sum(p)); }\n"),
            ("geom.mtn", "pub struct Point { x: i32, pub y: i32 }\npub fn origin() -> Point { Point { x: 1, y: 0 } }\npub fn sum(p: Point) -> i32 { p.x + p.y }\n"),
        ],
        "4\n5\n",
    );
}

#[test]
fn struct_literal_needs_every_field_accessible() {
    let msg = m(
        &[("main.mtn", "use geom::Point;\nfn main() { let p = Point { x: 1, y: 2 }; println(p.y); }\n"), ("geom.mtn", GEOM)],
        &["has private field(s) `x`", "so it cannot be constructed here", "add a `pub` constructor function"],
    );
    assert!(msg.contains("module geom") || msg.contains("module `geom`"), "{}", msg);
    // with a functional update the hidden fields are copied too
    m(
        &[("main.mtn", "use geom::{Point, origin};\nfn main() { let p = Point { y: 2, ..origin() }; println(p.y); }\n"), ("geom.mtn", GEOM)],
        &["has private field(s) `x`"],
    );
}

#[test]
fn pub_package_field_is_visible_in_the_package_only_by_rule() {
    runs(
        &[
            ("main.mtn", "use geom::Point;\nfn main() { let p = Point { x: 1, y: 2 }; println(p.x + p.y); }\n"),
            ("geom.mtn", "pub struct Point { pub(package) x: i32, pub y: i32 }\n"),
        ],
        "3\n",
    );
}

#[test]
fn tuple_struct_constructor_and_fields_follow_the_rule_per_field() {
    // constructor: one private field is enough to refuse it
    m(
        &[("main.mtn", "use geom::Pair;\nfn main() { let p = Pair(1, 2); println(p.0); }\n"), ("geom.mtn", "pub struct Pair(pub i32, i32);\n")],
        &["tuple struct `Pair` has private field(s) `.1`", "constructed"],
    );
    // all public: fine, and the fields read
    runs(
        &[("main.mtn", "use geom::Pair;\nfn main() { let p = Pair(1, 2); println(p.0 + p.1); }\n"), ("geom.mtn", "pub struct Pair(pub i32, pub i32);\n")],
        "3\n",
    );
    // reading a private positional field
    m(
        &[("main.mtn", "use geom::make;\nfn main() { let p = make(); println(p.1); }\n"), ("geom.mtn", "pub struct Pair(pub i32, i32);\npub fn make() -> Pair { Pair(1, 2) }\n")],
        &["field `1` of the tuple struct `Pair` is private"],
    );
    // a pattern names the fields
    m(
        &[
            ("main.mtn", "use geom::make;\nuse geom::Pair;\nfn main() { let p = make(); match p { Pair(a, b) => println(a + b) } }\n"),
            ("geom.mtn", "pub struct Pair(pub i32, i32);\npub fn make() -> Pair { Pair(1, 2) }\n"),
        ],
        &["tuple struct `Pair` has private field(s) `.1`", "destructured"],
    );
}

#[test]
fn descendants_see_private_fields_siblings_do_not() {
    runs(
        &[
            ("main.mtn", "fn main() { println(shape::area::of(shape::unit())); }\n"),
            ("shape.mtn", "pub struct Sq { side: i32 }\npub fn unit() -> Sq { Sq { side: 1 } }\n"),
            ("shape/area.mtn", "pub fn of(s: shape::Sq) -> i32 { s.side * 6 }\n"),
        ],
        "6\n",
    );
    m(
        &[
            ("main.mtn", "fn main() { println(report::show(shape::unit())); }\n"),
            ("shape.mtn", "pub struct Sq { side: i32 }\npub fn unit() -> Sq { Sq { side: 1 } }\n"),
            ("report.mtn", "pub fn show(s: shape::Sq) -> i32 { s.side }\n"),
        ],
        &["field `side` of the struct `Sq` is private to module `shape`", "module `report` cannot read or write it", "report.mtn"],
    );
}

// ====================================================================================== methods and traits

const BANK: &str = "pub struct Account { pub id: i32, balance: i32 }\nimpl Account {\n    pub fn open(id: i32) -> Account { Account { id: id, balance: 0 } }\n    fn audit(borrow self) -> i32 { self.balance }\n    pub(package) fn peek(borrow self) -> i32 { self.balance + 1 }\n    fn secretMake() -> Account { Account { id: 0, balance: 99 } }\n    pub fn total(borrow self) -> i32 { self.audit() + Account::secretMake().balance }\n}\n";

#[test]
fn private_method_call_is_refused() {
    let msg = m(
        &[("main.mtn", "use bank::Account;\nfn main() { let a = Account::open(1); println(a.audit()); }\n"), ("bank.mtn", BANK)],
        &["the method `audit` of `Account` is private to module `bank`", "root module cannot call it", "pub fn audit"],
    );
    assert!(msg.contains("bank.mtn"), "{}", msg);
}

#[test]
fn private_associated_function_is_refused() {
    m(
        &[("main.mtn", "use bank::Account;\nfn main() { let a = Account::secretMake(); println(a.id); }\n"), ("bank.mtn", BANK)],
        &["the method `secretMake` of `Account` is private to module `bank`", "pub fn secretMake"],
    );
}

#[test]
fn pub_and_pub_package_methods_work_and_own_module_may_call_private_ones() {
    runs(
        &[("main.mtn", "use bank::Account;\nfn main() { let a = Account::open(1); println(a.peek()); println(a.total()); println(a.id); }\n"), ("bank.mtn", BANK)],
        "1\n99\n1\n",
    );
}

#[test]
fn impl_block_in_another_module_keeps_the_written_visibility() {
    // the impl lives in `ext` (a sibling of `model`); its private method is private to `ext`
    let model = "pub struct Item { pub n: i32 }\n";
    let ext_ok = "use model::Item;\nimpl Item {\n    pub fn doubled(borrow self) -> i32 { self.n * 2 }\n    fn hidden(borrow self) -> i32 { self.n * 3 }\n    pub fn tripled(borrow self) -> i32 { self.hidden() }\n}\n";
    runs(
        &[
            ("main.mtn", "use model::Item;\nfn main() { let i = Item { n: 4 }; println(i.doubled()); println(i.tripled()); }\n"),
            ("model.mtn", model),
            ("ext.mtn", ext_ok),
        ],
        "8\n12\n",
    );
    m(
        &[
            ("main.mtn", "use model::Item;\nfn main() { let i = Item { n: 4 }; println(i.hidden()); }\n"),
            ("model.mtn", model),
            ("ext.mtn", ext_ok),
        ],
        &["the method `hidden` of `Item` is private to module `ext`"],
    );
}

#[test]
fn impl_in_a_sibling_module_cannot_read_private_fields() {
    m(
        &[
            ("main.mtn", "use model::Item;\nfn main() { let i = Item::new(); println(i.get()); }\n"),
            ("model.mtn", "pub struct Item { n: i32 }\nimpl Item { pub fn new() -> Item { Item { n: 1 } } }\n"),
            ("ext.mtn", "use model::Item;\nimpl Item { pub fn get(borrow self) -> i32 { self.n } }\n"),
        ],
        &["field `n` of the struct `Item` is private to module `model`", "module `ext` cannot read or write it"],
    );
}

#[test]
fn trait_methods_are_as_visible_as_the_trait_and_impls_need_no_visibility() {
    runs(
        &[
            ("main.mtn", "use shapes::{Area, Square};\nfn main() { let s = Square { side: 3 }; println(s.area()); println(shapes::total(s)); }\n"),
            ("shapes.mtn", "pub trait Area { fn area(borrow self) -> i32; }\npub struct Square { pub side: i32 }\nimpl Area for Square { fn area(borrow self) -> i32 { self.side * self.side } }\npub fn total<T: Area>(t: T) -> i32 { t.area() + 1 }\n"),
        ],
        "9\n10\n",
    );
    // the trait itself is private: a use of it from another module is refused
    m(
        &[
            ("main.mtn", "use shapes::Area;\nfn main() { println(1); }\n"),
            ("shapes.mtn", "trait Area { fn area(borrow self) -> i32; }\n"),
        ],
        &["trait `Area` is private to module `shapes`"],
    );
}

#[test]
fn enum_variants_are_as_visible_as_the_enum() {
    runs(
        &[
            ("main.mtn", "use kind::Kind;\nfn main() { let k = Kind::Big(3); match k { Kind::Big(n) => println(n), Kind::Small => println(0) } }\n"),
            ("kind.mtn", "pub enum Kind { Big(i32), Small }\n"),
        ],
        "3\n",
    );
    m(
        &[
            ("main.mtn", "fn main() { let k = kind::Kind::Small; match k { kind::Kind::Small => println(0), kind::Kind::Big(n) => println(n) } }\n"),
            ("kind.mtn", "enum Kind { Big(i32), Small }\n"),
        ],
        &["enum `Kind` is private to module `kind`"],
    );
}

// ====================================================================================== private types in public signatures

#[test]
fn private_type_in_public_signature_is_refused_everywhere_it_can_appear() {
    let cases: &[(&str, &str)] = &[
        ("parameter", "struct Hidden { v: i32 }\npub fn f(h: Hidden) -> i32 { h.v }\n"),
        ("return type", "struct Hidden { v: i32 }\npub fn f() -> Hidden { Hidden { v: 1 } }\n"),
        ("public field", "struct Hidden { v: i32 }\npub struct S { pub h: Hidden }\n"),
        ("enum variant", "struct Hidden { v: i32 }\npub enum E { A(Hidden), B }\n"),
        ("bound", "trait Hidden { fn f(borrow self) -> i32; }\npub fn g<T: Hidden>(t: T) -> i32 { t.f() }\n"),
        ("where clause", "trait Hidden { fn f(borrow self) -> i32; }\npub fn g<T>(t: T) -> i32 where T: Hidden { t.f() }\n"),
        ("type alias", "struct Hidden { v: i32 }\npub type Alias = Hidden;\n"),
        ("nested generic argument", "struct Hidden { v: i32 }\npub fn f(h: Option<Hidden>) -> i32 { 1 }\n"),
        ("Box", "struct Hidden { v: i32 }\npub fn f(h: Box<Hidden>) -> i32 { 1 }\n"),
        ("Box<dyn>", "trait Hidden { fn f(borrow self) -> i32; }\npub fn f(h: Box<dyn Hidden>) -> i32 { 1 }\n"),
        ("function pointer", "struct Hidden { v: i32 }\npub fn f(g: fn(Hidden) -> i32) -> i32 { 1 }\n"),
        ("closure type", "struct Hidden { v: i32 }\npub fn f(g: fn(i32) -> Hidden) -> i32 { 1 }\n"),
        ("const", "struct Hidden { v: i32 }\npub const C: Option<Hidden> = None;\n"),
        ("method of a pub type", "struct Hidden { v: i32 }\npub struct P { pub n: i32 }\nimpl P { pub fn get(borrow self) -> Hidden { Hidden { v: self.n } } }\n"),
    ];
    for (what, src) in cases {
        let msg = m(&[("main.mtn", "fn main() { println(1); }\n"), ("a.mtn", src)], &["private type in public signature", "`Hidden`"]);
        assert!(msg.contains("a.mtn"), "{}: {}", what, msg);
        assert!(msg.contains("less visible") || msg.contains("only private"), "{}: {}", what, msg);
    }
}

#[test]
fn impl_header_exposes_the_narrower_of_trait_and_type() {
    // `impl Conv<Hidden> for Open`: the impl is as visible as Conv and Open (pub); Hidden is private -> refused
    m(
        &[
            ("main.mtn", "fn main() { println(1); }\n"),
            ("a.mtn", "struct Hidden { v: i32 }\npub trait Conv<T> { fn conv(borrow self) -> i32; }\npub struct Open { pub n: i32 }\nimpl Conv<Hidden> for Open { fn conv(borrow self) -> i32 { self.n } }\n"),
        ],
        &["private type in public signature", "`Hidden`", "impl"],
    );
    // a private type behind a private trait is fine
    accepts(&[
        ("main.mtn", "fn main() { println(1); }\n"),
        ("a.mtn", "struct Hidden { v: i32 }\ntrait Conv<T> { fn conv(borrow self) -> i32; }\npub struct Open { pub n: i32 }\nimpl Conv<Hidden> for Open { fn conv(borrow self) -> i32 { self.n } }\n"),
    ]);
}

#[test]
fn matching_or_narrower_visibility_is_accepted_in_signatures() {
    accepts(&[
        ("main.mtn", "fn main() { println(1); }\n"),
        (
            "a.mtn",
            "pub struct Open { pub n: i32 }\npub(package) struct Mid { pub n: i32 }\nstruct Hidden { v: i32 }\n\
             pub fn f(o: Open) -> Open { o }\npub(package) fn g(m: Mid, o: Open) -> Mid { m }\nfn h(x: Hidden, m: Mid) -> Hidden { x }\n\
             pub struct S { pub o: Open, pub(package) m: Mid, hidden: Hidden }\n",
        ),
    ]);
    // a pub(package) fn may not take a private type, and a pub fn may not take a pub(package) type
    m(&[("main.mtn", "fn main() {}\n"), ("a.mtn", "struct Hidden { v: i32 }\npub(package) fn g(x: Hidden) -> i32 { 1 }\n")], &["private type in public signature", "pub(package)"]);
    m(&[("main.mtn", "fn main() {}\n"), ("a.mtn", "pub(package) struct Mid { pub n: i32 }\npub fn g(x: Mid) -> i32 { 1 }\n")], &["private type in public signature", "pub(package)"]);
}

// ====================================================================================== exemptions and realistic programs

#[test]
fn generated_code_is_never_refused() {
    // actors (private state), generators, closures, spawn, drop glue and the prelude `Allocator` in a nested module
    runs(
        &[
            ("main.mtn", "use work::Counter;\nfn main() {\n    let c = Counter::spawn();\n    c.send(Counter::bump(4));\n    c.send(Counter::show());\n}\n"),
            (
                "work.mtn",
                "pub actor Counter {\n    state n: i32 = 0;\n    on bump(by: i32) { self.n = self.n + by; }\n    on show() { println(self.n); }\n}\n",
            ),
        ],
        "4\n",
    );
    runs(
        &[
            ("main.mtn", "use work::gen;\nfn main() {\n    for v in gen(3) { println(v); }\n    println(work::apply(5));\n}\n"),
            ("work.mtn", "pub fn gen(n: i32) -> Generator<i32> { yield n; yield n + 1; }\npub fn apply(x: i32) -> i32 { let f = |y: i32| y + 1; f(x) }\n"),
        ],
        "3\n4\n6\n",
    );
    accepts(&[
        ("main.mtn", "fn main() { println(1); }\n"),
        ("mem.mtn", "pub struct Arena { used: i32 }\nimpl Allocator for Arena {\n    fn alloc(borrow mut self, size: usize, align: usize) -> *mut u8 { let z: usize = 0; let p = z as *mut u8; p }\n    fn dealloc(borrow mut self, ptr: *mut u8, size: usize) { }\n}\n"),
    ]);
}

#[test]
fn single_files_without_inline_mods_are_unaffected() {
    // one module sees all its own items
    let dir = common::fresh(std::env::temp_dir().join(format!("mtn_p14m3_single_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))));
    fs::create_dir_all(&dir).unwrap();
    let t = Tree(dir);
    write(&t.0, "one.mtn", "struct P { x: i32 }\nimpl P { fn get(borrow self) -> i32 { self.x } }\nfn hidden() -> i32 { 3 }\nfn main() { let p = P { x: 4 }; println(p.get() + hidden() + p.x); }\n");
    let o = mtnc().arg("run").arg(t.0.join("one.mtn")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "11\n");
}

#[test]
fn single_file_inline_mods_are_checked_too() {
    let dir = common::fresh(std::env::temp_dir().join(format!("mtn_p14m3_inl_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))));
    fs::create_dir_all(&dir).unwrap();
    let t = Tree(dir);
    write(&t.0, "one.mtn", "mod m { fn hidden() -> i32 { 3 }\n pub fn open() -> i32 { hidden() } }\nfn main() { println(m::hidden()); }\n");
    let o = mtnc().arg("check").arg(t.0.join("one.mtn")).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("function `hidden` is private to module `m`"), "{}", text(&o));
}

#[test]
fn the_message_names_item_module_use_site_and_the_pub_form() {
    let msg = m(
        &[
            ("main.mtn", "fn main() { println(network::server::run()); }\n"),
            ("user.mtn", "fn secret() -> i32 { 1 }\n"),
            ("network/server.mtn", "pub fn run() -> i32 { user::secret() }\n"),
        ],
        &[],
    );
    for needle in ["`secret`", "module `user`", "network/server.mtn:1:1 (module network::server)", "pub fn secret", "pub(package) fn secret"] {
        assert!(msg.contains(needle), "missing `{}` in {}", needle, msg);
    }
}

#[test]
fn library_root_re_exports_a_flat_api() {
    // lib.mtn presents a flat public API with `pub use` (Document 15 §8.5); a library is checked, not run
    let t = tree(&[
        ("mountain.toml", "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n"),
        ("lib.mtn", "pub use a::b::Thing;\npub use a::b::make;\n"),
        ("a/b.mtn", "pub struct Thing { pub v: i32 }\npub fn make() -> Thing { Thing { v: 1 } }\n"),
    ]);
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(&t.0).output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
    }
    // ... and a re-export of something private is refused in the same place
    let t2 = tree(&[
        ("mountain.toml", "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n"),
        ("lib.mtn", "pub use a::b::Thing;\n"),
        ("a/b.mtn", "struct Thing { pub v: i32 }\n"),
    ]);
    let o = mtnc().arg("check").arg(&t2.0).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("struct `Thing` is private to module `a::b`"), "{}", text(&o));
}

#[test]
fn tuple_struct_visibility_forms_parse_and_apply_per_field() {
    // `pub (i32, i32)` is `pub` followed by a tuple type; `pub(package)` is the restricted form
    runs(
        &[
            ("main.mtn", "use t::{P, Q};\nfn main() { let p = P(1, 2); let q = Q((1, 2), 3); println(p.0 + q.1); println(t::inner(t::mk())); }\n"),
            ("t.mtn", "pub struct P(pub(package) i32, pub i32);\npub struct Q(pub (i32, i32), pub i32);\npub struct R((i32, i32));\npub struct W(pub R);\npub fn mk() -> W { W(R((7, 8))) }\npub fn inner(w: W) -> i32 { w.0.0.0 }\n"),
        ],
        "4\n7\n",
    );
    m(
        &[
            ("main.mtn", "fn main() { println(t::inner(t::mk())); println(t::mk().0.0.0); }\n"),
            ("t.mtn", "pub struct R((i32, i32));\npub struct W(pub R);\npub fn mk() -> W { W(R((7, 8))) }\npub fn inner(w: W) -> i32 { w.0.0.0 }\n"),
        ],
        &["field `0` of the tuple struct `R` is private to module `t`"],
    );
}

#[test]
fn private_fields_are_refused_in_closures_nested_functions_and_match_scrutinees() {
    let cfg = "pub struct Config { port: i32, pub verbose: i32 }\nimpl Config { pub fn default() -> Config { Config { port: 80, verbose: 1 } } }\n";
    for body in [
        "let c = Config::default(); let f = |x: i32| c.port + x; println(f(1));",
        "let c = Config::default(); fn inner(c: borrow cfg::Config) -> i32 { c.port } println(inner(borrow c));",
        "let c = Config::default(); match c.port { 80 => println(1), _ => println(0) }",
        "let c = Config::default(); if c.port > 1 { println(1); }",
        "let c = Config::default(); let mut i = 0; while i < c.port { i = i + 1; } println(i);",
    ] {
        m(
            &[("main.mtn", &format!("use cfg::Config;\nfn main() {{ {} }}\n", body)), ("cfg.mtn", cfg)],
            &["field `port` of the struct `Config` is private to module `cfg`"],
        );
    }
    // the same bodies with the public field are fine
    runs(
        &[("main.mtn", "use cfg::Config;\nfn main() { let c = Config::default(); let f = |x: i32| c.verbose + x; println(f(1)); match c.verbose { 1 => println(10), _ => println(0) } }\n"), ("cfg.mtn", cfg)],
        "2\n10\n",
    );
}

#[test]
fn private_field_through_a_type_alias_is_refused() {
    m(
        &[
            ("main.mtn", "use t::{Alias, make};\nfn main() { let a: Alias = make(); println(a.hidden); }\n"),
            ("t.mtn", "pub struct S { hidden: i32 }\npub type Alias = S;\npub fn make() -> S { S { hidden: 3 } }\n"),
        ],
        &["field `hidden` of the struct `S` is private"],
    );
}

#[test]
fn generic_struct_fields_and_methods_follow_the_rule() {
    let coll = "pub struct Stack<T> { items: T, n: i32 }\nimpl<T> Stack<T> {\n    pub fn new(x: T) -> Stack<T> { Stack { items: x, n: 1 } }\n    pub fn count(borrow self) -> i32 { self.n }\n    fn hidden(borrow self) -> i32 { 5 }\n}\n";
    runs(
        &[("main.mtn", "use coll::Stack;\nfn main() { let s: Stack<i32> = Stack::new(3); println(s.count()); }\n"), ("coll.mtn", coll)],
        "1\n",
    );
    m(
        &[("main.mtn", "use coll::Stack;\nfn main() { let s: Stack<i32> = Stack::new(3); println(s.n); }\n"), ("coll.mtn", coll)],
        &["field `n` of the struct `Stack` is private"],
    );
    m(
        &[("main.mtn", "use coll::Stack;\nfn main() { let s: Stack<i32> = Stack::new(3); println(s.hidden()); }\n"), ("coll.mtn", coll)],
        &["the method `hidden` of `Stack` is private"],
    );
}

#[test]
fn one_mistake_gives_one_error_per_place() {
    let msg = m(
        &[("main.mtn", "use user::secret;\nfn main() { println(secret()); }\n"), ("user.mtn", "fn secret() -> i32 { 1 }\n")],
        &["`secret`"],
    );
    // one for the `use` line and one for the call through the imported name? no: the call uses the import, which is
    // already refused once -- the count of errors stays at the places that name the private item
    assert!(msg.matches("error:").count() <= 2, "{}", msg);
}

#[test]
fn type_errors_inside_methods_name_the_file_of_the_impl() {
    // found while probing M3: a type error inside a method used to be reported at the root module
    let msg = m(
        &[
            ("main.mtn", "fn main() { println(shapes::deep::Sq::new().area()); }\n"),
            ("shapes.mtn", ""),
            ("shapes/deep.mtn", "pub struct Sq { pub s: i32 }\nimpl Sq {\n    pub fn new() -> Sq { Sq { s: 2 } }\n    pub fn area(borrow self) -> i32 { let x: bool = self.s; 1 }\n}\n"),
        ],
        &["--> shapes/deep.mtn (module shapes::deep)"],
    );
    assert!(!msg.contains("--> main.mtn (root module)"), "{}", msg);
    // two modules with a method of the same name: say that the module is not known rather than name a wrong one
    let msg = m(
        &[
            ("main.mtn", "fn main() { println(a::A::new().size() + b::B::new().size()); }\n"),
            ("a.mtn", "pub struct A { pub s: i32 }\nimpl A { pub fn new() -> A { A { s: 1 } }\n pub fn size(borrow self) -> i32 { let x: bool = self.s; 1 } }\n"),
            ("b.mtn", "pub struct B { pub s: i32 }\nimpl B { pub fn new() -> B { B { s: 1 } }\n pub fn size(borrow self) -> i32 { self.s } }\n"),
        ],
        &["several modules declare a method of this name"],
    );
    assert!(!msg.contains("(root module)"), "{}", msg);
}
