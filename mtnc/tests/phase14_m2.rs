//! Phase 14 M2: the module tree and name resolution inside one package.
//! Every package is built in its own unique temp directory (pid + counter) that is removed afterwards.
use mtnc::resolve::{demangle, mangle};
use std::collections::BTreeSet;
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
    let d = std::env::temp_dir().join(format!("mtn_p14m2_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst)));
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

fn emit_ir(files: &[(&str, &str)]) -> String {
    let t = tree(files);
    let o = mtnc().arg("build").arg(&t.0).arg("--emit-ir").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    String::from_utf8_lossy(&o.stdout).to_string()
}

// ====================================================================================== the scenarios

#[test]
fn naming_collision_network_utils_and_parsing_utils() {
    // Document 15 §7: two files named utils.mtn in different directories, both defining `helper`
    runs(
        &[
            ("main.mtn", "use network::utils::helper as nh;\nuse parsing::utils;\nfn helper() -> i32 { 1 }\nfn main() {\n    println(helper());\n    println(nh());\n    println(utils::helper());\n    println(network::utils::helper());\n    println(parsing::utils::helper());\n}\n"),
            ("network/utils.mtn", "pub fn helper() -> i32 { 10 }\n"),
            ("parsing/utils.mtn", "pub fn helper() -> i32 { 20 }\n"),
        ],
        "1\n10\n20\n10\n20\n",
    );
}

#[test]
fn namespace_directory_without_a_file() {
    runs(
        &[
            ("main.mtn", "use deep::inner::f;\nfn main() { println(f(2)); println(deep::inner::f(3)); }\n"),
            ("deep/inner.mtn", "pub fn f(x: i32) -> i32 { x * 100 }\n"),
        ],
        "200\n300\n",
    );
}

#[test]
fn file_and_directory_with_the_same_name() {
    // network.mtn holds the items of `network`; network/client.mtn is its submodule
    runs(
        &[
            ("main.mtn", "use network::Config;\nuse network::client::connect;\nfn main() {\n    let c = Config { port: 80 };\n    println(c.port);\n    println(connect(c.port));\n}\n"),
            ("network.mtn", "pub struct Config { pub port: i32 }\n"),
            ("network/client.mtn", "use network::Config;\npub fn connect(p: i32) -> i32 { let c = Config { port: p + 1 }; c.port }\n"),
        ],
        "80\n81\n",
    );
}

#[test]
fn six_levels_of_nesting() {
    runs(
        &[
            ("main.mtn", "use a::b::c::d::e::f::deepest;\nfn main() { println(deepest()); println(a::b::c::d::e::f::deepest() + 1); }\n"),
            ("a/b/c/d/e/f.mtn", "pub fn deepest() -> i32 { 6 }\n"),
        ],
        "6\n7\n",
    );
}

#[test]
fn cyclic_references_between_modules_are_fine() {
    runs(
        &[
            ("main.mtn", "use even::isEven;\nfn main() { println(isEven(10)); println(isEven(7)); }\n"),
            ("even.mtn", "use odd::isOdd;\npub fn isEven(n: i32) -> bool { if n == 0 { true } else { isOdd(n - 1) } }\n"),
            ("odd.mtn", "use even::isEven;\npub fn isOdd(n: i32) -> bool { if n == 0 { false } else { isEven(n - 1) } }\n"),
        ],
        "true\nfalse\n",
    );
}

#[test]
fn pub_use_facade_reexports() {
    runs(
        &[
            ("main.mtn", "use api::Thing;\nuse api::make as build;\nfn main() { let t: Thing = build(4); println(t.v); }\n"),
            ("api.mtn", "pub use inner::deep::Thing;\npub use inner::deep::make;\n"),
            ("inner/deep.mtn", "pub struct Thing { pub v: i32 }\npub fn make(v: i32) -> Thing { Thing { v: v * 2 } }\n"),
        ],
        "8\n",
    );
}

#[test]
fn inline_mod_in_one_file_used_from_another() {
    runs(
        &[
            ("main.mtn", "use utilities::math::square;\nuse utilities::strings::twice;\nfn main() { println(square(7)); println(twice(5)); println(utilities::math::square(2)); }\n"),
            ("utilities.mtn", "pub mod math {\n    pub fn square(x: i32) -> i32 { x * x }\n}\npub mod strings {\n    pub fn twice(x: i32) -> i32 { math_helper(x) }\n    fn math_helper(x: i32) -> i32 { x + x }\n}\n"),
        ],
        "49\n10\n4\n",
    );
}

#[test]
fn nested_inline_modules_see_their_parents_items() {
    // Document 15 §8.4: a nested inline module sees the items of its enclosing modules, private ones included
    runs(
        &[(
            "main.mtn",
            "fn base() -> i32 { 40 }\nmod outer {\n    fn mid() -> i32 { 2 }\n    mod inner {\n        fn go() -> i32 { mid() }\n        pub fn total() -> i32 { go() + 1 }\n    }\n    pub fn all() -> i32 { inner::total() }\n}\nfn main() { println(outer::all()); println(base()); }\n",
        )],
        "3\n40\n",
    );
}

#[test]
fn use_rename_and_brace_lists() {
    runs(
        &[
            ("main.mtn", "use m::{one, two as deux, Three};\nuse m::one as uno;\nfn main() { println(one()); println(deux()); println(uno()); let t = Three { v: 3 }; println(t.v); }\n"),
            ("m.mtn", "pub fn one() -> i32 { 1 }\npub fn two() -> i32 { 2 }\npub struct Three { pub v: i32 }\n"),
        ],
        "1\n2\n1\n3\n",
    );
}

#[test]
fn locals_shadow_imported_names() {
    runs(
        &[
            ("main.mtn", "use m::value;\nfn main() {\n    println(value());\n    let value = 5;\n    println(value);\n    let f = |value: i32| value + 1;\n    println(f(10));\n}\n"),
            ("m.mtn", "pub fn value() -> i32 { 9 }\n"),
        ],
        "9\n5\n11\n",
    );
}

#[test]
fn generics_traits_impls_and_dyn_across_modules() {
    runs(
        &[
            ("main.mtn", "use shapes::Shape;\nuse shapes::circle::Circle;\nuse shapes::square::Square;\nuse util::{largest, Ranked};
impl Ranked for i32 { fn rank(borrow self) -> i32 { self } }\nfn total(a: Box<dyn Shape>, b: Box<dyn Shape>) -> i32 { a.area() + b.area() }\nfn main() {\n    let c = Circle { r: 2 };\n    let s = Square { side: 3 };\n    println(c.area());\n    println(s.area());\n    let d: Box<dyn Shape> = Box::new(Circle { r: 5 });\n    let e: Box<dyn Shape> = Box::new(Square { side: 4 });\n    println(total(d, e));\n    println(largest(3, 8));\n}\n"),
            ("shapes.mtn", "pub trait Shape { fn area(borrow self) -> i32; }\n"),
            ("shapes/circle.mtn", "use shapes::Shape;\npub struct Circle { pub r: i32 }\nimpl Shape for Circle { fn area(borrow self) -> i32 { self.r * self.r * 3 } }\n"),
            ("shapes/square.mtn", "use shapes::Shape;\npub struct Square { pub side: i32 }\nimpl Shape for Square { fn area(borrow self) -> i32 { self.side * self.side } }\n"),
            ("util.mtn", "pub trait Ranked { fn rank(borrow self) -> i32; }\npub fn largest<T: Ranked>(a: T, b: T) -> T { if a.rank() > b.rank() { a } else { b } }\n"),
        ],
        "12\n9\n91\n8\n",
    );
}

#[test]
fn closures_and_function_values_across_modules() {
    runs(
        &[
            ("main.mtn", "use ops::{apply, makeAdder, add};\nfn main() {\n    println(apply(3, 4, add));\n    let add5 = makeAdder(5);\n    println(add5(10));\n    println(apply(6, 7, |a, b| a * b));\n}\n"),
            ("ops.mtn", "pub fn apply(a: i32, b: i32, op: fn(i32, i32) -> i32) -> i32 { op(a, b) }\npub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn makeAdder(n: i32) -> fn(i32) -> i32 { move |x: i32| x + n }\n"),
        ],
        "7\n15\n42\n",
    );
}

#[test]
fn drop_in_two_modules_with_the_same_type_name() {
    runs(
        &[
            ("main.mtn", "use a::Guard as GA;\nuse b::Guard as GB;\nfn main() {\n    let x = GA { id: 1 };\n    let y = GB { id: 2 };\n    println(x.id + y.id);\n}\n"),
            ("a.mtn", "pub struct Guard { pub id: i32 }\nimpl Drop for Guard { fn drop(borrow mut self) { print(\"drop a \"); println(self.id); } }\n"),
            ("b.mtn", "pub struct Guard { pub id: i32 }\nimpl Drop for Guard { fn drop(borrow mut self) { print(\"drop b \"); println(self.id); } }\n"),
        ],
        "3\ndrop b 2\ndrop a 1\n",
    );
}

#[test]
fn spawn_and_channel_across_modules() {
    runs(
        &[
            ("main.mtn", "use work::{producer, total};\nfn main() {\n    let (tx, rx) = channel::<i64>(4);\n    let p = spawn move { producer(tx, 100) };\n    println(total(rx));\n    println(p.join());\n}\n"),
            ("work.mtn", "pub fn producer(tx: Sender<i64>, n: i64) -> i64 {\n    let mut i: i64 = 1;\n    while i <= n { tx.send(i); i = i + 1; }\n    n\n}\npub fn total(rx: Receiver<i64>) -> i64 {\n    let mut s: i64 = 0;\n    loop { match rx.recv() { Some(v) => { s = s + v; } None => { break; } } }\n    s\n}\n"),
        ],
        "5050\n100\n",
    );
}

#[test]
fn enums_and_match_across_modules() {
    runs(
        &[
            ("main.mtn", "use shape::Shape;\nuse shape::describe;\nfn main() {\n    println(describe(Shape::Circle(2)));\n    println(describe(Shape::Rect(3, 4)));\n    println(describe(shape::Shape::Empty));\n    let s = Shape::Rect(1, 1);\n    match s { Shape::Rect(w, h) => println(w + h), _ => println(0) }\n}\n"),
            ("shape.mtn", "pub enum Shape { Circle(i32), Rect(i32, i32), Empty }\npub fn describe(s: Shape) -> i32 { match s { Shape::Circle(r) => r * 3, Shape::Rect(w, h) => w * h, Shape::Empty => 0 } }\n"),
        ],
        "6\n12\n0\n2\n",
    );
}

#[test]
fn actors_with_the_same_name_in_two_modules() {
    // the bare message name is ambiguous between the two actors (the checker says so, with source paths);
    // the qualified spelling works. Only one actor prints, so the output order is fixed.
    runs(
        &[
            ("main.mtn", "use a::Counter as CA;\nuse b::Counter as CB;\nfn main() {\n    let x = CA::spawn();\n    let y = CB::spawn();\n    x.send(CA::inc(5));\n    y.send(CB::inc(7));\n    x.send(CA::show());\n}\n"),
            ("a.mtn", "pub actor Counter {\n    state n: i32 = 0;\n    on inc(by: i32) { self.n = self.n + by; }\n    on show() { println(self.n); }\n}\n"),
            ("b.mtn", "pub actor Counter {\n    state n: i32 = 100;\n    on inc(by: i32) { self.n = self.n + by; }\n    on show() { println(self.n); }\n}\n"),
        ],
        "5\n",
    );
    let msg = rejects(
        &[
            ("main.mtn", "use a::Counter as CA;\nfn main() { let x = CA::spawn(); x.send(inc(1)); }\n"),
            ("a.mtn", "pub actor Counter { state n: i32 = 0; on inc(by: i32) { self.n = self.n + by; } }\n"),
            ("b.mtn", "pub actor Counter { state n: i32 = 0; on inc(by: i32) { self.n = self.n + by; } }\n"),
        ],
        &["a::Counter", "b::Counter", "main.mtn"],
    );
    assert!(!msg.contains("_M1"), "a mangled name leaked into a message:\n{}", msg);
}

#[test]
fn generators_in_two_modules_with_the_same_function_name() {
    runs(
        &[
            ("main.mtn", "use a::count as ca;\nuse b::count as cb;\nfn main() {\n    let mut s = 0;\n    for v in ca() { s += v; }\n    println(s);\n    let mut t = 0;\n    for v in cb() { t += v; }\n    println(t);\n}\n"),
            ("a.mtn", "pub fn count() -> Generator<i32> { yield 1; yield 2; yield 3; }\n"),
            ("b.mtn", "pub fn count() -> Generator<i32> { yield 10; yield 20; }\n"),
        ],
        "6\n30\n",
    );
}

#[test]
fn consts_statics_and_aliases_across_modules() {
    runs(
        &[
            ("main.mtn", "use cfg::{LIMIT, Id, SCALE};\nfn main() {\n    let x: Id = 5;\n    println(x * SCALE);\n    println(LIMIT);\n    println(cfg::LIMIT + 1);\n}\n"),
            ("cfg.mtn", "pub const LIMIT: i32 = 100;\npub const SCALE: i32 = 3;\npub type Id = i32;\n"),
        ],
        "15\n100\n101\n",
    );
}

#[test]
fn turbofish_through_a_module_path() {
    runs(
        &[
            ("main.mtn", "fn main() { println(conv::pick::<i32>(4)); println(conv::pick::<f64>(1.5)); }\n"),
            ("conv.mtn", "pub fn pick<T>(x: T) -> T { x }\n"),
        ],
        "4\n1.5\n",
    );
}

#[test]
fn associated_functions_and_methods_through_module_paths() {
    runs(
        &[
            ("main.mtn", "fn main() {\n    let p = geo::Point::new(3, 4);\n    println(p.sum());\n    println(geo::Point::origin().sum());\n    println(geo::Point::new(1, 1).scaled(5).sum());\n}\n"),
            ("geo.mtn", "pub struct Point { pub x: i32, pub y: i32 }\nimpl Point {\n    pub fn new(x: i32, y: i32) -> Point { Point { x: x, y: y } }\n    pub fn origin() -> Point { Point { x: 0, y: 0 } }\n    pub fn sum(borrow self) -> i32 { self.x + self.y }\n    pub fn scaled(borrow self, k: i32) -> Point { Point { x: self.x * k, y: self.y * k } }\n}\n"),
        ],
        "7\n0\n10\n",
    );
}

#[test]
fn impl_for_a_type_of_another_module_and_trait_bounds() {
    runs(
        &[
            ("main.mtn", "use model::Item;\nuse traits::Describe;\nuse traits::report;\nfn main() { let i = Item { n: 4 }; println(i.describe()); println(report(i)); }\n"),
            ("model.mtn", "pub struct Item { pub n: i32 }\n"),
            ("traits.mtn", "use model::Item;\npub trait Describe { fn describe(borrow self) -> i32; }\nimpl Describe for Item { fn describe(borrow self) -> i32 { self.n * 10 } }\npub fn report<T: Describe>(x: T) -> i32 { x.describe() + 1 }\n"),
        ],
        "40\n41\n",
    );
}

#[test]
fn where_clauses_and_generic_structs_across_modules() {
    runs(
        &[
            ("main.mtn", "use gen::{Wrapper, Show};\nstruct Num { n: i32 }\nimpl Show for Num { fn show(borrow self) -> i32 { self.n } }\nfn main() { let w = Wrapper { inner: Num { n: 9 } }; println(w.shown()); }\n"),
            ("gen.mtn", "pub trait Show { fn show(borrow self) -> i32; }\npub struct Wrapper<T> { pub inner: T }\nimpl<T> Wrapper<T> where T: Show { pub fn shown(borrow self) -> i32 { self.inner.show() + 1 } }\n"),
        ],
        "10\n",
    );
}

#[test]
fn single_file_and_package_give_the_same_output() {
    let single = "mod m {\n    pub fn double(x: i32) -> i32 { x * 2 }\n    pub struct P { pub v: i32 }\n    impl P { pub fn get(borrow self) -> i32 { self.v + 1 } }\n}\nuse m::double;\nuse m::P;\nfn main() { println(double(4)); let p = P { v: 9 }; println(p.get()); }\n";
    let package: &[(&str, &str)] = &[
        ("main.mtn", "use m::double;\nuse m::P;\nfn main() { println(double(4)); let p = P { v: 9 }; println(p.get()); }\n"),
        ("m.mtn", "pub fn double(x: i32) -> i32 { x * 2 }\npub struct P { pub v: i32 }\nimpl P { pub fn get(borrow self) -> i32 { self.v + 1 } }\n"),
    ];
    let t = tree(&[("one.mtn", single)]);
    let o = mtnc().arg("run").arg(t.0.join("one.mtn")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let single_out = String::from_utf8_lossy(&o.stdout).to_string();
    assert_eq!(single_out, "8\n10\n");
    runs(package, &single_out);
}

#[test]
fn file_creation_order_does_not_change_the_result() {
    let files: Vec<(&str, &str)> = vec![
        ("main.mtn", "use a::fa;\nuse b::fb;\nuse c::fc;\nfn main() { println(fa() + fb() + fc()); }\n"),
        ("a.mtn", "pub fn fa() -> i32 { helper() }\nfn helper() -> i32 { 1 }\n"),
        ("b.mtn", "pub fn fb() -> i32 { helper() }\nfn helper() -> i32 { 20 }\n"),
        ("c/d.mtn", "pub fn helper() -> i32 { 300 }\n"),
        ("c.mtn", "pub fn fc() -> i32 { helper() + d::helper() }\nfn helper() -> i32 { 4000 }\n"),
    ];
    let reference = emit_ir(&files);
    let mut orders: Vec<Vec<usize>> = vec![vec![4, 3, 2, 1, 0], vec![2, 0, 4, 1, 3], vec![1, 3, 0, 4, 2], vec![3, 4, 1, 0, 2]];
    orders.push((0..5).collect());
    for order in orders {
        let shuffled: Vec<(&str, &str)> = order.iter().map(|&i| files[i]).collect();
        assert_eq!(emit_ir(&shuffled), reference, "order {:?}", order);
    }
    runs(&files, "4321\n");
    assert!(reference.contains("helper_M1c1d"), "the helper of c::d must be mangled with its module path");
}

// ====================================================================================== collision freedom

#[test]
fn mangled_names_are_injective_and_round_trip() {
    let segs = ["a", "b", "a_b", "b_c", "a1", "ab", "x", "a_", "_a", "m2", "n11"];
    let names = ["f", "g", "f_M", "Foo", "a", "b_c", "h2", "T9"];
    let mut seen = BTreeSet::new();
    let mut count = 0;
    for n in names {
        for d in 0..=3 {
            let mut idx = vec![0usize; d];
            loop {
                let path: Vec<String> = idx.iter().map(|&i| segs[i].to_string()).collect();
                let m = mangle(&path, n);
                assert!(seen.insert(m.clone()), "collision: {:?} {} -> {}", path, n, m);
                assert!(m.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{}", m);
                assert!(!m.contains('$') && !m.contains(':'));
                // the first character of the item name is kept
                assert_eq!(m.chars().next(), n.chars().next());
                if !path.is_empty() {
                    let want = format!("{}::{}", path.join("::"), n);
                    assert_eq!(demangle(&m), want, "{}", m);
                    assert_eq!(demangle(&format!("type `{}` has no field", m)), format!("type `{}` has no field", want));
                } else {
                    assert_eq!(m, n);
                }
                count += 1;
                // next index tuple
                let mut k = d;
                loop {
                    if k == 0 {
                        break;
                    }
                    k -= 1;
                    idx[k] += 1;
                    if idx[k] < segs.len() {
                        break;
                    }
                    idx[k] = 0;
                    if k == 0 {
                        k = usize::MAX;
                        break;
                    }
                }
                if d == 0 || k == usize::MAX {
                    break;
                }
            }
        }
    }
    assert!(count > 10_000, "only {} combinations", count);
    // the two classic cases
    assert_ne!(mangle(&["a_b".to_string()], "c"), mangle(&["a".to_string()], "b_c"));
    assert_eq!(demangle(&mangle(&["a_b".to_string()], "c")), "a_b::c");
    assert_eq!(demangle(&mangle(&["a".to_string()], "b_c")), "a::b_c");
    // demangle leaves ordinary text alone
    assert_eq!(demangle("expected `i32`, found `String` in _Mx and f_M and x_M0"), "expected `i32`, found `String` in _Mx and f_M and x_M0");
}

#[test]
fn a_b_c_and_a_b_underscore_c_do_not_collide() {
    runs(
        &[
            ("main.mtn", "fn main() { println(a_b::c()); println(a::b_c()); println(a::b::c()); }\n"),
            ("a_b.mtn", "pub fn c() -> i32 { 1 }\n"),
            ("a.mtn", "pub fn b_c() -> i32 { 2 }\n"),
            ("a/b.mtn", "pub fn c() -> i32 { 3 }\n"),
        ],
        "1\n2\n3\n",
    );
}

/// Every symbol the IR defines or declares; LLVM silently renames a clashing symbol to `name.1`, so a name
/// with a `.<digits>` tail would be a collision.
fn ir_symbols(ir: &str) -> Vec<String> {
    let mut v = Vec::new();
    for line in ir.lines() {
        let l = line.trim_start();
        if l.starts_with("define ") || l.starts_with("declare ") || (l.starts_with('@') && l.contains(" = ")) {
            if let Some(at) = l.find('@') {
                let rest = &l[at + 1..];
                let name: String = if rest.starts_with('"') {
                    rest[1..].split('"').next().unwrap_or("").to_string()
                } else {
                    rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.' || *c == '$').collect()
                };
                v.push(name);
            }
        }
    }
    v
}

fn assert_no_renamed_symbols(ir: &str) {
    let syms = ir_symbols(ir);
    assert!(!syms.is_empty());
    for s in syms.iter().filter(|s| s.starts_with("mtn_") || s.starts_with("__mtn")) {
        let tail = s.rsplit('.').next().unwrap_or("");
        let renamed = s.contains('.') && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) && !s.starts_with("llvm.");
        assert!(!renamed, "symbol `{}` looks like an LLVM rename after a clash", s);
    }
    let defined: Vec<&String> = ir.lines().filter(|l| l.starts_with("define ")).filter_map(|l| syms.iter().find(|s| l.contains(&format!("@{}(", s)) || l.contains(&format!("@\"{}\"(", s)))).collect();
    let set: BTreeSet<&&String> = defined.iter().collect();
    assert_eq!(set.len(), defined.len(), "a function is defined twice");
}

#[test]
fn items_named_like_runtime_and_libc_symbols_in_modules() {
    let libc = ["malloc", "free", "printf", "exit", "memcpy", "strlen", "abort", "puts", "write", "main", "mtn_panic", "pthread_create"];
    let mut body = String::new();
    let mut calls = String::new();
    for (i, n) in libc.iter().enumerate() {
        body.push_str(&format!("pub fn {}() -> i32 {{ {} }}\n", n, i + 1));
        calls.push_str(&format!("    println(sys::{}());\n", n));
    }
    let main = format!("fn main() {{\n{}}}\n", calls);
    let files: Vec<(&str, &str)> = vec![("main.mtn", main.as_str()), ("sys.mtn", body.as_str())];
    let want: String = (1..=libc.len()).map(|i| format!("{}\n", i)).collect();
    runs(&files, &want);
    assert_no_renamed_symbols(&emit_ir(&files));
    // and the same names at the root of a package
    let root_body: String = libc.iter().filter(|n| **n != "main").enumerate().map(|(i, n)| format!("fn {}() -> i32 {{ {} }}\n", n, i + 1)).collect();
    let root_main = format!("{}fn main() {{ println(malloc() + free() + printf()); }}\n", root_body);
    runs(&[("main.mtn", root_main.as_str())], "6\n");
}

#[test]
fn generic_instances_closures_dyn_and_drop_glue_do_not_clash() {
    let files: Vec<(&str, &str)> = vec![
        ("main.mtn", "use a::{poke as pa, Thing as TA, Shape as SA, Sq as QA};\nuse b::{poke as pb, Thing as TB, Shape as SB, Sq as QB};\nfn poke<T>(x: T) -> T { x }\nfn main() {\n    println(poke(1));\n    println(pa(2));\n    println(pb(3));\n    println(pa(1.5));\n    println(pb(2.5));\n    println(a::run());\n    println(b::run());\n    let x = TA { v: 1 };\n    let y = TB { v: 2 };\n    println(x.v + y.v);\n    let s: Box<dyn SA> = Box::new(QA { s: 2 });\n    let t: Box<dyn SB> = Box::new(QB { s: 5 });\n    println(s.area());\n    println(t.area());\n}\n"),
        ("a.mtn", "pub fn poke<T>(x: T) -> T { x }\npub struct Thing { pub v: i32 }\nimpl Drop for Thing { fn drop(borrow mut self) { println(100 + self.v); } }\npub trait Shape { fn area(borrow self) -> i32; }\npub struct Sq { pub s: i32 }\nimpl Shape for Sq { fn area(borrow self) -> i32 { self.s * self.s } }\npub fn run() -> i32 { let k = 10; let f = |x: i32| x + k; f(1) }\n"),
        ("b.mtn", "pub fn poke<T>(x: T) -> T { x }\npub struct Thing { pub v: i32 }\nimpl Drop for Thing { fn drop(borrow mut self) { println(200 + self.v); } }\npub trait Shape { fn area(borrow self) -> i32; }\npub struct Sq { pub s: i32 }\nimpl Shape for Sq { fn area(borrow self) -> i32 { self.s + self.s } }\npub fn run() -> i32 { let k = 20; let f = |x: i32| x * k; f(2) }\n"),
    ];
    runs(&files, "1\n2\n3\n1.5\n2.5\n11\n40\n3\n4\n10\n202\n101\n");
    assert_no_renamed_symbols(&emit_ir(&files));
}

// ====================================================================================== the error kinds

#[test]
fn error_unknown_name_names_file_and_module() {
    let m = rejects(&[("main.mtn", "mod m { pub fn f() -> i32 { nothing } }\nfn main() {}\n")], &["undefined variable `nothing`", "main.mtn", "module m", "m::f"]);
    assert!(!m.contains("_M1"), "{}", m);
}

#[test]
fn error_unknown_module() {
    rejects(&[("main.mtn", "fn main() { foo::bar(); }\n")], &["unknown module or item `foo`", "foo::bar", "paths start at the package root", "main.mtn:1:1", "root module"]);
}

#[test]
fn error_unknown_item_in_module() {
    rejects(
        &[("main.mtn", "fn main() { network::nothing(); }\n"), ("network.mtn", "pub fn x() {}\n")],
        &["there is no item or module `nothing` in module `network`", "main.mtn"],
    );
    rejects(&[("main.mtn", "use network::nothing;\nfn main() {}\n"), ("network.mtn", "pub fn x() {}\n")], &["`use network::nothing`", "no item or module `nothing` in module `network`"]);
}

#[test]
fn error_use_of_an_unknown_module() {
    rejects(&[("main.mtn", "use nowhere::Thing;\nfn main() {}\n")], &["unknown module or item `nowhere`", "paths start at the package root"]);
}

#[test]
fn error_use_clashes_with_an_item_or_another_use() {
    rejects(&[("main.mtn", "use a::x;\nfn x() {}\nfn main() {}\n"), ("a.mtn", "pub fn x() {}\n")], &["`x` is imported by this `use`", "already exists", "no shadowing", "main.mtn:1:1"]);
    rejects(&[("main.mtn", "use a::x;\nuse b::x;\nfn main() {}\n"), ("a.mtn", "pub fn x() {}\n"), ("b.mtn", "pub fn x() {}\n")], &["`x` is imported twice", "rename one with `as`", "main.mtn:2:1"]);
}

#[test]
fn error_reserved_module_names() {
    rejects(&[("main.mtn", "mod thread { pub fn f() {} }\nfn main() {}\n")], &["reserved name", "`thread`", "main.mtn:1:1"]);
    rejects(&[("main.mtn", "mod std { }\nfn main() {}\n")], &["reserved name", "`std`"]);
    rejects(&[("main.mtn", "mod match { }\nfn main() {}\n")], &["`match`", "keyword"]);
    // files and directories (package loading names the file)
    rejects(&[("main.mtn", "fn main() {}\n"), ("thread.mtn", "fn f() {}\n")], &["thread.mtn", "reserved"]);
    rejects(&[("main.mtn", "fn main() {}\n"), ("std/x.mtn", "fn f() {}\n")], &["std", "reserved"]);
    rejects(&[("main.mtn", "fn main() {}\n"), ("drop.mtn", "fn f() {}\n")], &["drop.mtn", "reserved"]);
}

#[test]
fn error_item_name_with_the_mangling_marker() {
    rejects(&[("main.mtn", "fn f_M1a() {}\nfn main() {}\n")], &["reserved name", "`f_M1a`", "_M"]);
}

#[test]
fn error_cycle_of_imports() {
    let m = rejects(&[("main.mtn", "use a::X;\nfn main() {}\n"), ("a.mtn", "use b::X;\n"), ("b.mtn", "use a::X;\n")], &["cycle of imports", "a::X", "b::X"]);
    assert_eq!(m.matches("cycle of imports").count() >= 1, true);
}

#[test]
fn error_self_super_crate() {
    for w in ["self", "super", "crate"] {
        rejects(&[("main.mtn", &format!("use {}::x;\nfn main() {{}}\n", w))], &["paths start at the package root", &format!("`use {}::x`", w)]);
    }
    rejects(&[("main.mtn", "fn main() { super::f(); }\n")], &["paths start at the package root", "`super::f`"]);
    rejects(&[("main.mtn", "fn main() { crate::f(); }\n")], &["paths start at the package root"]);
    rejects(&[("main.mtn", "fn main() { self::f(); }\nfn f() {}\n")], &["paths start at the package root"]);
}

#[test]
fn error_glob_import() {
    rejects(&[("main.mtn", "use a::*;\nfn main() {}\n"), ("a.mtn", "pub fn x() {}\n")], &["list the names you need", "main.mtn:1:"]);
}

#[test]
fn error_std_paths_are_phase_16() {
    rejects(&[("main.mtn", "use std::collections::Map;\nfn main() {}\n")], &["not yet supported", "Phase 16", "main.mtn", "root module"]);
    rejects(&[("main.mtn", "fn main() { let x = std::io::readFile(1); }\n")], &["not yet supported", "Phase 16"]);
    rejects(&[("main.mtn", "mod m { use std::io::File; }\nfn main() {}\n")], &["Phase 16", "module m"]);
}

#[test]
fn error_file_directory_inline_collisions() {
    // a root item and a file module of the same name
    rejects(&[("main.mtn", "fn user() {}\nfn main() {}\n"), ("user.mtn", "fn f() {}\n")], &["`user` is declared as a module and as function `user`", "main.mtn:1:1"]);
    // an inline `mod` and a file of the same name
    rejects(&[("main.mtn", "mod x { }\nfn main() {}\n"), ("x.mtn", "fn f() {}\n")], &["`mod x` collides", "file or directory"]);
    // an inline `mod` and a directory of the same name
    rejects(&[("main.mtn", "mod x { }\nfn main() {}\n"), ("x/y.mtn", "fn f() {}\n")], &["`mod x` collides"]);
    // two inline modules of one name
    rejects(&[("main.mtn", "mod x { }\nmod x { }\nfn main() {}\n")], &["`mod x` collides", "another inline"]);
    // an item and an inline module of one name
    rejects(&[("main.mtn", "mod x { }\nfn x() {}\nfn main() {}\n")], &["`x` is declared as a module and as function `x`"]);
}

#[test]
fn error_main_and_lib_together_and_missing_main() {
    rejects(&[("main.mtn", "fn main() {}\n"), ("lib.mtn", "\n")], &["both main.mtn and lib.mtn"]);
    rejects(&[("main.mtn", "fn f() {}\n")], &["has no `fn main`", "main.mtn"]);
    // a `main` in another module is not the entry point
    rejects(&[("main.mtn", "fn f() {}\n"), ("m.mtn", "pub fn main() {}\n")], &["has no `fn main`"]);
}

#[test]
fn error_importing_a_variant_or_a_missing_item() {
    rejects(&[("main.mtn", "use a::Color::Red;\nfn main() {}\n"), ("a.mtn", "pub enum Color { Red }\n")], &["`Red` is a variant of the enum `Color`", "use a::Color;"]);
}

#[test]
fn error_import_statements_are_gated() {
    rejects(&[("main.mtn", "import http;\nfn main() {}\n")], &["`http` is not listed in `[dependencies]`"]);
}

#[test]
fn error_a_module_used_as_a_value_or_type() {
    rejects(&[("main.mtn", "fn main() { let x = network; }\n"), ("network.mtn", "pub fn f() {}\n")], &["`network` is a module, not a value"]);
}

#[test]
fn error_nested_use_or_mod_in_a_function_body() {
    rejects(&[("main.mtn", "fn main() { use a::f; }\n"), ("a.mtn", "pub fn f() {}\n")], &["not supported inside a function body"]);
}

#[test]
fn parse_errors_name_the_file() {
    rejects(&[("main.mtn", "fn main() {}\n"), ("m.mtn", "fn f( {\n")], &["m.mtn:"]);
}

#[test]
fn messages_of_the_type_checker_show_source_paths_not_mangled_names() {
    let m = rejects(
        &[
            ("main.mtn", "use shapes::Circle;\nfn main() { let c = Circle { r: 1 }; let x: i32 = c; }\n"),
            ("shapes.mtn", "pub struct Circle { pub r: i32 }\n"),
        ],
        &["shapes::Circle", "main.mtn", "root module"],
    );
    assert!(!m.contains("_M"), "{}", m);
    let m = rejects(&[("main.mtn", "fn main() {}\n"), ("a/b.mtn", "fn f() -> i32 { true }\n")], &["a::b::f", "a/b.mtn", "module a::b"]);
    assert!(!m.contains("_M"), "{}", m);
}

// ====================================================================================== command line

#[test]
fn single_file_commands_are_unchanged() {
    let t = tree(&[("hello.mtn", "fn main() { println(42); }\n")]);
    let f = t.0.join("hello.mtn");
    let o = mtnc().arg("check").arg(&f).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("checked 1 file(s), 0 errors"), "{}", text(&o));
    let o = mtnc().arg("run").arg(&f).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "42\n");
    // a loose file cannot `use` another file; the message says what to do
    let t = tree(&[("one.mtn", "use other::f;\nfn main() {}\n")]);
    let o = mtnc().arg("check").arg(t.0.join("one.mtn")).output().unwrap();
    assert!(!o.status.success());
    let all = text(&o);
    assert!(all.contains("unknown module or item `other`") && all.contains("mountain.toml"), "{}", all);
    // a loose file may use its own inline modules
    let t = tree(&[("two.mtn", "mod m { pub fn f() -> i32 { 3 } }\nuse m::f;\nfn main() { println(f()); }\n")]);
    let o = mtnc().arg("run").arg(t.0.join("two.mtn")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "3\n", "{}", text(&o));
}

#[test]
fn build_writes_target_package_name_and_dash_o_works() {
    let t = tree(&[("mountain.toml", "[package]\nname = \"my-app\"\nversion = \"1.0.0\"\n"), ("main.mtn", "fn main() { println(7); }\n")]);
    let o = mtnc().arg("build").arg(&t.0).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let exe = t.0.join("target").join("my-app");
    assert!(exe.exists(), "{}", text(&o));
    let r = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&r.stdout), "7\n");
    let out = t.0.join("custom_name");
    let o = mtnc().arg("build").arg(&t.0).arg("-o").arg(&out).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(out.exists());
    // the build leaves no temp object next to the executable
    assert!(!t.0.join("target").join("my-app.o").exists());
}

#[test]
fn default_path_is_the_current_directory() {
    let t = tree(&[("main.mtn", "fn main() { println(11); }\n")]);
    let o = mtnc().arg("run").current_dir(&t.0).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "11\n", "{}", text(&o));
    let o = mtnc().arg("check").current_dir(&t.0).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let o = mtnc().arg("build").current_dir(&t.0).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(t.0.join("target").join("app").exists());
}

#[test]
fn library_package_builds_with_the_documented_message() {
    let t = tree(&[("mountain.toml", "[package]\nname = \"mylib\"\nversion = \"1.0.0\"\n"), ("lib.mtn", "pub fn f() -> i32 { 1 }\n")]);
    let o = mtnc().arg("build").arg(&t.0).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("library `mylib` checked (no executable; `.mtnlib` artifacts arrive with Phase 24)"), "{}", text(&o));
    assert!(!t.0.join("target").exists());
    let o = mtnc().arg("run").arg(&t.0).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("library"), "{}", text(&o));
    // a library with a type error is rejected
    let t = tree(&[("mountain.toml", "[package]\nname = \"mylib\"\nversion = \"1.0.0\"\n"), ("lib.mtn", "pub fn f() -> i32 { true }\n")]);
    let o = mtnc().arg("build").arg(&t.0).output().unwrap();
    assert!(!o.status.success());
}

#[test]
fn dependencies_are_gated_until_m4() {
    let t = tree(&[("mountain.toml", "[package]\nname = \"app\"\nversion = \"1.0.0\"\n[dependencies]\nhelper = { path = \"../helper\" }\n"), ("main.mtn", "fn main() {}\n")]);
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(&t.0).output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
        assert!(text(&o).contains("not yet supported by codegen — Phase 14"), "{}: {}", cmd, text(&o));
    }
}

#[test]
fn check_on_a_directory_without_manifest_walks_files_and_packages() {
    let t = tree(&[
        ("mountain.toml", "[package]\nname = \"outer\"\nversion = \"1.0.0\"\n"),
    ]);
    // build a plain directory (no manifest at its root) holding a loose file and a package
    let root = t.0.join("plain");
    write(&root, "loose.mtn", "fn main() { println(1); }\n");
    write(&root, "pkg/mountain.toml", MANIFEST);
    write(&root, "pkg/main.mtn", "use m::f;\nfn main() { println(f()); }\n");
    write(&root, "pkg/m.mtn", "pub fn f() -> i32 { 2 }\n");
    let o = mtnc().arg("check").arg(&root).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("checked 1 package(s) and 1 file(s), 0 errors"), "{}", text(&o));
    // the package is checked as a package: its module file is not checked as a loose file (it has no `main`,
    // but `use`/modules are fine); a broken module file makes the whole check fail with the file named
    write(&root, "pkg/m.mtn", "pub fn f() -> i32 { true }\n");
    let o = mtnc().arg("check").arg(&root).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("m.mtn"), "{}", text(&o));
}

#[test]
fn check_on_a_package_also_checks_examples_below_it() {
    let t = tree(&[("main.mtn", "fn main() {}\n"), ("examples/one.mtn", "fn main() { println(1); }\n"), ("examples/p/mountain.toml", MANIFEST), ("examples/p/main.mtn", "fn main() {}\n")]);
    let o = mtnc().arg("check").arg(&t.0).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("2 package(s) and 1 file(s)"), "{}", text(&o));
    write(&t.0, "examples/one.mtn", "fn main() { let x: i32 = true; }\n");
    let o = mtnc().arg("check").arg(&t.0).output().unwrap();
    assert!(!o.status.success());
}

#[test]
fn files_below_examples_tests_target_are_not_modules() {
    // the example uses an item that does not exist anywhere in the package; it must not become a module
    runs(&[("main.mtn", "fn main() { println(5); }\n"), ("examples/zzz.mtn", "fn broken( {\n"), ("target/t.mtn", "garbage\n")], "5\n");
}

#[test]
fn a_user_item_named_like_a_compiler_known_name_keeps_todays_behaviour() {
    // in the root module and in a file module a user `struct Box` or `fn drop` shadows the compiler-known name
    // for that module only; other modules still see the compiler-known one
    runs(
        &[
            ("main.mtn", "use m::Ordering;\nfn main() { let o = Ordering { v: 3 }; println(o.v); let b = Box::new(4); println(*b); }\n"),
            ("m.mtn", "pub struct Ordering { pub v: i32 }\n"),
        ],
        "3\n4\n",
    );
}

#[test]
fn compiler_known_names_work_in_every_module_without_use() {
    runs(
        &[
            ("main.mtn", "fn main() { deep::a::go(); }\n"),
            ("deep/a.mtn", "pub fn go() {\n    let b = Box::new(5);\n    println(*b);\n    let (tx, rx) = channel::<i32>(2);\n    tx.send(9);\n    match rx.recv() { Some(v) => println(v), None => println(0) }\n    let t = thread::spawnOS(move || { 7 });\n    println(t.join());\n    eprintln(\"to stderr\");\n    let o: Option<i32> = Some(3);\n    match o { Some(v) => println(v), None => println(0) }\n}\n"),
        ],
        "5\n9\n7\n3\n",
    );
}

#[test]
fn compiler_known_names_list_matches_progress_md() {
    let progress = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("PROGRESS.md")).unwrap();
    for n in mtnc::known::all_sorted() {
        assert!(progress.contains(&format!("`{}`", n)), "`{}` is compiler-known but missing from PROGRESS.md", n);
    }
}

// ====================================================================================== 20 realistic project trees

macro_rules! project {
    ($name:ident, $want:expr, [$(($f:expr, $t:expr)),+ $(,)?]) => {
        #[test]
        fn $name() {
            runs(&[$(($f, $t)),+], $want);
        }
    };
}

project!(project_01_bank_accounts, "70\ninsufficient funds\n70\n", [
    ("main.mtn", "use bank::account::Account;\nfn main() {\n    let mut a = Account::open(100);\n    match a.withdraw(30) { Ok(b) => println(b), Err(e) => println(e) }\n    match a.withdraw(500) { Ok(b) => println(b), Err(e) => println(e) }\n    println(a.balance());\n}\n"),
    ("bank/account.mtn", "pub struct Account { balance: i32 }\nimpl Account {\n    pub fn open(initial: i32) -> Account { Account { balance: initial } }\n    pub fn balance(borrow self) -> i32 { self.balance }\n    pub fn withdraw(borrow mut self, n: i32) -> Result<i32, String> {\n        if n > self.balance { return Err(String::from(\"insufficient funds\")); }\n        self.balance = self.balance - n;\n        Ok(self.balance)\n    }\n}\n"),
]);

project!(project_02_geometry, "25\n5\n", [
    ("main.mtn", "use geo::point::Point;\nuse geo::line::lengthSquared;\nfn main() {\n    let a = Point { x: 0, y: 0 };\n    let b = Point { x: 3, y: 4 };\n    println(lengthSquared(a, b));\n    println(geo::line::manhattan(Point { x: 1, y: 1 }, Point { x: 4, y: 3 }));\n}\n"),
    ("geo/point.mtn", "pub struct Point { pub x: i32, pub y: i32 }\n"),
    ("geo/line.mtn", "use geo::point::Point;\npub fn lengthSquared(a: Point, b: Point) -> i32 { let dx = b.x - a.x; let dy = b.y - a.y; dx * dx + dy * dy }\npub fn manhattan(a: Point, b: Point) -> i32 { (b.x - a.x) + (b.y - a.y) }\n"),
]);

project!(project_03_linked_list, "9\n3\n", [
    ("main.mtn", "use list::{build, sum, len};\nfn main() {\n    let l = build(3);\n    println(sum(borrow l));\n    println(len(borrow l));\n}\n"),
    ("list.mtn", "pub struct Node { pub val: i32, pub next: Option<Box<Node>> }\npub fn build(n: i32) -> Option<Box<Node>> { if n == 0 { return None; } return Some(Box::new(Node { val: n + 1, next: build(n - 1) })); }\npub fn sum(head: borrow Option<Box<Node>>) -> i32 { match head { Some(b) => b.val + sum(borrow b.next), None => 0 } }\npub fn len(head: borrow Option<Box<Node>>) -> i32 { match head { Some(b) => 1 + len(borrow b.next), None => 0 } }\n"),
]);

project!(project_04_state_machine, "3\n0\n", [
    ("main.mtn", "use fsm::{State, step};\nfn main() {\n    let mut s = State::Idle;\n    let mut n = 0;\n    while n < 3 { s = step(s); n += 1; }\n    println(fsm::code(s));\n    println(fsm::code(State::Idle));\n}\n"),
    ("fsm.mtn", "pub enum State { Idle, Running, Done }\npub fn step(s: State) -> State { match s { State::Idle => State::Running, State::Running => State::Done, State::Done => State::Done } }\npub fn code(s: State) -> i32 { match s { State::Idle => 0, State::Running => 1, State::Done => 3 } }\n"),
]);

project!(project_05_math_library, "6\ntrue\n10\n", [
    ("main.mtn", "use math::gcd::gcd;\nuse math::prime::{isPrime, countBelow};\nfn main() { println(gcd(48, 18)); println(isPrime(97)); println(countBelow(30)); }\n"),
    ("math/gcd.mtn", "pub fn gcd(a: i32, b: i32) -> i32 { if b == 0 { a } else { gcd(b, a % b) } }\n"),
    ("math/prime.mtn", "pub fn isPrime(n: i32) -> bool {\n    if n < 2 { return false; }\n    let mut d = 2;\n    while d * d <= n { if n % d == 0 { return false; } d += 1; }\n    true\n}\npub fn countBelow(n: i32) -> i32 { let mut c = 0; let mut i = 2; while i < n { if isPrime(i) { c += 1; } i += 1; } c }\n"),
]);

project!(project_06_recursion, "55\n120\n", [
    ("main.mtn", "fn main() { println(fib::fib(10)); println(fact::fact(5)); }\n"),
    ("fib.mtn", "pub fn fib(n: i32) -> i32 { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }\n"),
    ("fact.mtn", "pub fn fact(n: i32) -> i32 { if n <= 1 { 1 } else { n * fact(n - 1) } }\n"),
]);

project!(project_07_plugins_with_dyn, "1\n2\n3\n", [
    ("main.mtn", "use plugin::Plugin;\nuse plugins::alpha::Alpha;\nuse plugins::beta::Beta;\nfn code(p: Box<dyn Plugin>) -> i32 { p.id() }\nfn main() {\n    println(code(Box::new(Alpha { n: 1 })));\n    println(code(Box::new(Beta { n: 1 })));\n    println(code(Box::new(Alpha { n: 2 })));\n}\n"),
    ("plugin.mtn", "pub trait Plugin { fn id(borrow self) -> i32; }\n"),
    ("plugins/alpha.mtn", "use plugin::Plugin;\npub struct Alpha { pub n: i32 }\nimpl Plugin for Alpha { fn id(borrow self) -> i32 { self.n * 1 + if self.n == 2 { 1 } else { 0 } } }\n"),
    ("plugins/beta.mtn", "use plugin::Plugin;\npub struct Beta { pub n: i32 }\nimpl Plugin for Beta { fn id(borrow self) -> i32 { self.n + 1 } }\n"),
]);

project!(project_08_shared_constants, "1024\n2048\n9\n", [
    ("main.mtn", "use config::{BASE, Limits};\nuse net::window;\nuse disk::blocks;\nfn main() { println(BASE); println(window()); println(blocks() + Limits::extra()); }\n"),
    ("config.mtn", "pub const BASE: i32 = 1024;\npub struct Limits { }\nimpl Limits { pub fn extra() -> i32 { 1 } }\n"),
    ("net.mtn", "use config::BASE;\npub fn window() -> i32 { BASE * 2 }\n"),
    ("disk.mtn", "use config::BASE;\npub fn blocks() -> i32 { BASE / 128 }\n"),
]);

project!(project_09_matrix, "19\n50\n", [
    ("main.mtn", "use linalg::Mat2;\nfn main() {\n    let a = Mat2 { a: 1, b: 2, c: 3, d: 4 };\n    let b = Mat2 { a: 5, b: 6, c: 7, d: 8 };\n    let p = a.mul(b);\n    println(p.a);\n    println(p.d);\n}\n"),
    ("linalg.mtn", "pub struct Mat2 { pub a: i32, pub b: i32, pub c: i32, pub d: i32 }\nimpl Mat2 {\n    pub fn mul(borrow self, o: Mat2) -> Mat2 {\n        Mat2 { a: self.a * o.a + self.b * o.c, b: self.a * o.b + self.b * o.d, c: self.c * o.a + self.d * o.c, d: self.c * o.b + self.d * o.d }\n    }\n}\n"),
]);

project!(project_10_actor_counter, "15\n", [
    ("main.mtn", "use actors::counter::Counter;\nfn main() {\n    let c = Counter::spawn();\n    c.send(Counter::add(5));\n    c.send(Counter::add(10));\n    c.send(Counter::show());\n}\n"),
    ("actors/counter.mtn", "pub actor Counter {\n    state n: i32 = 0;\n    on add(by: i32) { self.n = self.n + by; }\n    on show() { println(self.n); }\n}\n"),
]);

project!(project_11_os_thread_worker, "5050\n", [
    ("main.mtn", "use worker::sumTo;\nfn main() {\n    let t = thread::spawnOS(move || { sumTo(100) });\n    println(t.join());\n}\n"),
    ("worker.mtn", "pub fn sumTo(n: i32) -> i32 { let mut s = 0; let mut i = 1; while i <= n { s += i; i += 1; } s }\n"),
]);

project!(project_12_channel_pipeline, "140\n", [
    ("main.mtn", "use stage::{produce, square};\nfn main() {\n    let (tx, rx) = channel::<i64>(4);\n    let (tx2, rx2) = channel::<i64>(4);\n    let p = spawn move { produce(tx, 7) };\n    let q = spawn move { square(rx, tx2) };\n    let mut total: i64 = 0;\n    loop { match rx2.recv() { Some(v) => { total = total + v; } None => { break; } } }\n    p.join();\n    q.join();\n    println(total);\n}\n"),
    ("stage.mtn", "pub fn produce(tx: Sender<i64>, n: i64) -> i64 { let mut i: i64 = 1; while i <= n { tx.send(i); i = i + 1; } n }\npub fn square(rx: Receiver<i64>, tx: Sender<i64>) -> i64 {\n    let mut c: i64 = 0;\n    loop { match rx.recv() { Some(v) => { tx.send(v * v); c = c + 1; } None => { break; } } }\n    c\n}\n"),
]);

project!(project_13_generic_pair, "2\n1\n7\n", [
    ("main.mtn", "use pair::Pair;\nfn main() {\n    let p = Pair { first: 1, second: 2 };\n    let q = p.swap();\n    println(q.first);\n    println(q.second);\n    println(pair::Pair { first: 7, second: 8 }.first);\n}\n"),
    ("pair.mtn", "pub struct Pair<T> { pub first: T, pub second: T }\nimpl<T> Pair<T> { pub fn swap(self) -> Pair<T> { Pair { first: self.second, second: self.first } } }\n"),
]);

project!(project_14_function_composition, "13\n10\n", [
    ("main.mtn", "use fnutil::{compose, double, inc};\nfn main() {\n    let f = compose(double, inc);\n    println(f(6));\n    let g = compose(inc, double);\n    println(g(4));\n}\n"),
    ("fnutil.mtn", "pub fn double(x: i32) -> i32 { x * 2 }\npub fn inc(x: i32) -> i32 { x + 1 }\npub fn compose(f: fn(i32) -> i32, g: fn(i32) -> i32) -> fn(i32) -> i32 { move |x: i32| g(f(x)) }\n"),
]);

project!(project_15_resources_drop_order, "work\nclose cache\nclose db\n", [
    ("main.mtn", "use res::db::Db;\nuse res::cache::Cache;\nfn main() {\n    let d = Db { id: 1 };\n    let c = Cache { id: 2 };\n    println(\"work\");\n}\n"),
    ("res/db.mtn", "pub struct Db { pub id: i32 }\nimpl Drop for Db { fn drop(borrow mut self) { println(\"close db\"); } }\n"),
    ("res/cache.mtn", "pub struct Cache { pub id: i32 }\nimpl Drop for Cache { fn drop(borrow mut self) { println(\"close cache\"); } }\n"),
]);

project!(project_16_generator_pipeline, "30\n", [
    ("main.mtn", "use seq::squares;\nfn main() { let mut s = 0; for v in squares(4) { s += v; } println(s); }\n"),
    ("seq.mtn", "pub fn squares(n: i32) -> Generator<i32> { let mut i = 1; while i <= n { yield i * i; i += 1; } }\n"),
]);

project!(project_17_same_names_everywhere, "11\n22\n33\n", [
    ("main.mtn", "use a::Config as CA;\nuse b::Config as CB;\nuse c::Config as CC;\nfn main() {\n    println(a::run(CA::new()));\n    println(b::run(CB::new()));\n    println(c::run(CC::new()));\n}\n"),
    ("a.mtn", "pub struct Config { pub v: i32 }\nimpl Config { pub fn new() -> Config { Config { v: 10 } } }\npub fn run(c: Config) -> i32 { c.v + 1 }\n"),
    ("b.mtn", "pub struct Config { pub v: i32 }\nimpl Config { pub fn new() -> Config { Config { v: 20 } } }\npub fn run(c: Config) -> i32 { c.v + 2 }\n"),
    ("c.mtn", "pub struct Config { pub v: i32 }\nimpl Config { pub fn new() -> Config { Config { v: 30 } } }\npub fn run(c: Config) -> i32 { c.v + 3 }\n"),
]);

project!(project_18_reexport_chain, "42\n", [
    ("main.mtn", "use api::answer;\nfn main() { println(answer()); }\n"),
    ("api.mtn", "pub use v1::answer;\n"),
    ("v1.mtn", "pub use core::answer;\n"),
    ("core.mtn", "pub use impl_::answer;\n"),
    ("impl_.mtn", "pub fn answer() -> i32 { 42 }\n"),
]);

project!(project_19_inline_modules_in_files, "12\n3\n", [
    ("main.mtn", "use app::ui::widgets::buttonWidth;\nuse app::ui::count;\nfn main() { println(buttonWidth()); println(count()); }\n"),
    ("app.mtn", "pub mod ui {\n    pub fn count() -> i32 { widgets::buttons() }\n    pub mod widgets {\n        pub fn buttonWidth() -> i32 { 4 * buttons() }\n        pub fn buttons() -> i32 { 3 }\n    }\n}\n"),
]);

project!(project_20_everything_together, "4\n23\nfinished\n", [
    ("main.mtn", "use shop::cart::{Cart, total};\nuse shop::price::unit;\nfn main() {\n    let c = Cart { items: 4, discount: 0 };\n    println(c.items);\n    println(total(c) + unit() * 0 + shop::price::unit());\n    println(shop::status());\n}\n"),
    ("shop.mtn", "pub fn status() -> String { String::from(\"finished\") }\n"),
    ("shop/cart.mtn", "use shop::price::unit;\npub struct Cart { pub items: i32, pub discount: i32 }\npub fn total(c: Cart) -> i32 { c.items * unit() - c.discount - 2 }\n"),
    ("shop/price.mtn", "pub fn unit() -> i32 { 5 }\n"),
]);

// ====================================================================================== paths in every position

#[test]
fn full_paths_without_use_in_every_position() {
    runs(
        &[
            ("main.mtn", "\
impl model::Item { fn doubled(borrow self) -> i32 { self.n * 2 } }
impl traits::Describe for model::Item { fn describe(borrow self) -> i32 { self.n + 100 } }
struct Holder { item: model::Item, shape: model::Shape }
type Alias = model::Item;
static START: i32 = model::BASE;
fn bounded<T: traits::Describe>(x: T) -> i32 { x.describe() }
fn wherever<T>(x: T) -> i32 where T: traits::Describe { x.describe() + 1 }
fn kind(s: model::Shape) -> i32 {
    match s {
        model::Shape::Circle(r) => r,
        model::Shape::Square(a, b) => a + b,
        model::Shape::Empty => 0,
    }
}
fn make() -> model::Item { model::Item { n: 4 } }
fn main() {
    let a: model::Item = make();
    let h = Holder { item: model::Item { n: 3 }, shape: model::Shape::Square(2, 5) };
    let al: Alias = model::Item { n: 8 };
    println(a.doubled());
    println(bounded(model::Item { n: 1 }));
    println(wherever(model::Item { n: 2 }));
    println(kind(h.shape));
    println(h.item.n);
    println(al.n);
    println(START);
    println(kind(model::Shape::Circle(9)) + kind(model::Shape::Empty));
    let dynamic: Box<dyn traits::Describe> = Box::new(model::Item { n: 6 });
    println(dynamic.describe());
    let w: model::Wrap<model::Item> = model::Wrap { inner: model::Item { n: 5 } };
    println(w.inner.n);
}
"),
            ("model.mtn", "pub struct Item { pub n: i32 }\npub enum Shape { Circle(i32), Square(i32, i32), Empty }\npub const BASE: i32 = 77;\npub struct Wrap<T> { pub inner: T }\n"),
            ("traits.mtn", "pub trait Describe { fn describe(borrow self) -> i32; }\n"),
        ],
        "8\n101\n103\n7\n3\n8\n77\n9\n106\n5\n",
    );
}

#[test]
fn paths_inside_inline_modules_and_nested_items() {
    runs(
        &[
            ("main.mtn", "use util::run;\nfn main() { println(run()); }\n"),
            ("util.mtn", "\
fn local() -> i32 { 5 }
mod inner {
    use data::Thing;
    pub fn build() -> Thing { Thing { v: 2 } }
    pub fn nested() -> i32 {
        fn local() -> i32 { 100 }
        local() + helper()
    }
    fn helper() -> i32 { 1 }
}
pub fn run() -> i32 {
    fn local() -> i32 { 7 }
    let t = inner::build();
    local() + t.v + inner::nested()
}
"),
            ("data.mtn", "pub struct Thing { pub v: i32 }\n"),
        ],
        "110\n",
    );
}

#[test]
fn struct_patterns_and_variant_names_with_module_paths() {
    runs(
        &[
            ("main.mtn", "use shapes::Shape;\nfn main() {\n    let s = shapes::Shape::Rect(2, 3);\n    match s {\n        shapes::Shape::Circle(r) => println(r),\n        Shape::Rect(w, h) => println(w * h),\n        Shape::Empty => println(0),\n    }\n    let o: Option<shapes::Shape> = Some(Shape::Circle(4));\n    match o { Some(Shape::Circle(r)) => println(r + 1), _ => println(-1) }\n}\n"),
            ("shapes.mtn", "pub enum Shape { Circle(i32), Rect(i32, i32), Empty }\n"),
        ],
        "6\n5\n",
    );
}

#[test]
fn closure_parameters_and_match_bindings_shadow_items() {
    runs(
        &[
            ("main.mtn", "use m::{count, Item};\nfn main() {\n    let f = |count: i32| count * 2;\n    println(f(4));\n    println(count());\n    let o = Some(5);\n    match o { Some(count) => println(count), None => println(0) }\n    for count in 0..2 { println(count); }\n    println(count());\n}\n"),
            ("m.mtn", "pub fn count() -> i32 { 99 }\npub struct Item { }\n"),
        ],
        "8\n99\n5\n0\n1\n99\n",
    );
}

#[test]
fn an_item_declared_after_its_use_and_modules_in_any_order() {
    runs(
        &[
            ("main.mtn", "fn main() { println(zeta::last() + alpha::first()); }\nuse alpha::first;\nuse zeta::last;\n"),
            ("zeta.mtn", "pub fn last() -> i32 { later() }\nfn later() -> i32 { 2 }\n"),
            ("alpha.mtn", "pub fn first() -> i32 { 1 }\n"),
        ],
        "3\n",
    );
}

#[test]
fn root_items_are_reachable_from_submodules_and_locals_win_over_modules() {
    runs(
        &[
            ("main.mtn", "struct Config { v: i32 }\nenum Mode { A, B }\nfn top() -> i32 { 5 }\nfn main() { println(util::go()); let a = 5; println(a); println(a::f()); }\n"),
            ("util.mtn", "pub fn go() -> i32 { let c = Config { v: 3 }; let m = Mode::B; top() + c.v + match m { Mode::A => 0, Mode::B => 10 } }\n"),
            ("a.mtn", "pub fn f() -> i32 { 1 }\n"),
        ],
        "18\n5\n1\n",
    );
}

#[test]
fn unknown_modules_in_type_and_impl_positions_and_inline_modules() {
    rejects(&[("main.mtn", "fn f(x: foo::Bar) {}\nfn main() {}\n")], &["unknown module or item `foo`", "foo::Bar"]);
    rejects(&[("main.mtn", "impl nope::T { }\nfn main() {}\n")], &["unknown module or item `nope`"]);
    let m = rejects(&[("main.mtn", "mod a { pub fn f() { b::g(); } }\nfn main() {}\n")], &["unknown module or item `b`", "module a", "main.mtn:1:"]);
    assert!(!m.contains("_M1"), "{}", m);
    rejects(&[("main.mtn", "mod a { use zzz::q; }\nfn main() {}\n")], &["`use zzz::q`", "module a"]);
}

#[test]
fn example_packages_build_and_run() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("packages");
    let want = [
        ("inventory", "42\nitems, newest first:\nwasher\nnut\nbolt\n3\ndrop item washer\ndrop item nut\ndrop item bolt\n"),
        ("shapes", "27\n16\nright\nleft\n25\n"),
        // Phase 14 M3: private fields, constructors, getters, builders, trait objects, helpers in a descendant module
        ("bank", "7\n75\ntrue\nfalse\n2\n"),
        ("store", "106\n207\n13\n"),
    ];
    for (name, out) in want {
        let o = mtnc().arg("run").arg(root.join(name)).output().unwrap();
        assert!(o.status.success(), "{}: {}", name, text(&o));
        assert_eq!(String::from_utf8_lossy(&o.stdout), out, "{}", name);
        // `mtnc run` of a package leaves nothing behind in the package directory
        assert!(!root.join(name).join("target").exists(), "{}", name);
    }
    let o = mtnc().arg("check").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}
