//! Phase 15 M0: `--target`, `#target` blocks (item and statement level), `export fn`, `import "js"` and the compile-time
//! rules of Document 21 §9.2, §9.3, §9.5a, §9.12 and §9.14. Every rejection goes through the real command line.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

/// `mtnc build file` (native) on `src`: the stage that reports unknown function names (`check` lets them through
/// until the prelude of Phase 16). Returns (success, all output).
fn build_native(src: &str) -> (bool, String) {
    let d = common::TempDir::new("p15m0nb");
    let f: PathBuf = d.path.join("t.mtn");
    fs::write(&f, src).unwrap();
    let o = mtnc().arg("build").arg(&f).arg("-o").arg(d.path.join("out.bin")).output().unwrap();
    (o.status.success(), text(&o))
}

/// `mtnc check [--target t] file` on `src`; returns (success, all output).
fn check_t(src: &str, target: &str) -> (bool, String) {
    let d = common::TempDir::new("p15m0");
    let f: PathBuf = d.path.join("t.mtn");
    fs::write(&f, src).unwrap();
    let mut c = mtnc();
    c.arg("check").arg(&f);
    if !target.is_empty() {
        c.args(["--target", target]);
    }
    let o = c.output().unwrap();
    (o.status.success(), text(&o))
}

fn ok(src: &str, target: &str) {
    let (s, t) = check_t(src, target);
    assert!(s, "expected `{}` check to pass:\n{}\n--- source:\n{}", target, t, src);
}

fn bad(src: &str, target: &str, needle: &str) {
    let (s, t) = check_t(src, target);
    assert!(!s, "expected `{}` check to fail:\n{}\n--- source:\n{}", target, t, src);
    assert!(t.contains(needle), "message `{}` missing from:\n{}\n--- source:\n{}", needle, t, src);
}

fn both_ok(src: &str) {
    ok(src, "native");
    ok(src, "wasm");
}

// ====================================================================================== flags

#[test]
fn help_and_usage_name_the_target_flag() {
    let o = mtnc().arg("--help").output().unwrap();
    let t = text(&o);
    assert!(t.contains("--target <t>") && t.contains("wasm"), "{}", t);
    let o = mtnc().output().unwrap();
    assert!(text(&o).contains("--target native|wasm"), "{}", text(&o));
}

#[test]
fn target_flag_is_strict_for_check_build_and_run() {
    let d = common::TempDir::new("p15m0f");
    write(&d.path, "h.mtn", "fn main() {}\n");
    let f = d.path.join("h.mtn");
    for cmd in ["check", "build", "run"] {
        let o = mtnc().arg(cmd).arg(&f).args(["--target", "arm"]).output().unwrap();
        assert!(!o.status.success());
        assert!(text(&o).contains("unknown target 'arm'") && text(&o).contains("`native` or `wasm`"), "{}: {}", cmd, text(&o));
        let o = mtnc().arg(cmd).arg(&f).args(["--target", "wasm", "--target", "native"]).output().unwrap();
        assert!(!o.status.success());
        assert!(text(&o).contains("the option `--target` is given twice"), "{}: {}", cmd, text(&o));
        let o = mtnc().arg(cmd).arg(&f).arg("--target").output().unwrap();
        assert!(!o.status.success());
        assert!(text(&o).contains("`--target` needs a value"), "{}: {}", cmd, text(&o));
        let o = mtnc().arg(cmd).arg(&f).arg("--threads").output().unwrap();
        assert!(!o.status.success());
        assert!(text(&o).contains("Phase 22"), "{}: {}", cmd, text(&o));
    }
}

#[test]
fn explicit_native_target_behaves_like_the_default() {
    let d = common::TempDir::new("p15m0n");
    write(&d.path, "h.mtn", "fn main() { println(\"hi\"); }\n");
    let f = d.path.join("h.mtn");
    let o = mtnc().arg("run").arg(&f).args(["--target", "native"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "hi\n");
}

#[test]
fn build_for_wasm_checks_first_and_reports_what_is_missing() {
    let d = common::TempDir::new("p15m0b");
    write(&d.path, "h.mtn", "fn main() { let x: i32 = true; }\n");
    let o = mtnc().arg("build").arg(d.path.join("h.mtn")).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("type error"), "{}", text(&o));
    assert!(text(&o).contains("no module produced"), "{}", text(&o));
}

#[test]
fn check_target_wasm_works_on_a_package_directory() {
    let d = common::TempDir::new("p15m0pk");
    write(&d.path, "mountain.toml", "[package]\nname = \"w\"\nversion = \"0.1.0\"\n");
    write(&d.path, "main.mtn", "#target(wasm) { import \"js\" fn now() -> f64; }\nfn main() { #target(wasm) { let t = now(); } }\n");
    let o = mtnc().arg("check").arg(&d.path).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let o = mtnc().arg("check").arg(&d.path).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

// ====================================================================================== item-level #target

#[test]
fn items_of_the_other_target_are_dropped_before_name_resolution() {
    let src = "#target(wasm) { fn only_wasm() -> i32 { 1 } }\n#target(native) { fn only_native() -> i32 { 2 } }\nfn main() { #target(wasm) { let a = only_wasm(); } #target(native) { let b = only_native(); } }\n";
    both_ok(src);
    // a name of the other target cannot be used (an unknown function is reported by `build`, Phase 10 rule)
    let use_it = "#target(wasm) { fn only_wasm() {} }\nfn g() { only_wasm(); }\nfn main() {}\n";
    let (s, t) = build_native(use_it);
    assert!(!s && t.contains("unknown function `only_wasm`"), "{}", t);
    ok(use_it, "wasm");
    // a struct of the other target is unknown to `check`, and the message says where it is defined
    bad("#target(wasm) { struct OnlyWasm { a: i32 } }\nfn main() { let p = OnlyWasm { a: 1 }; }\n", "native", "undefined struct `OnlyWasm` (it is defined only under `#target(wasm)`)");
}

#[test]
fn the_same_name_may_be_defined_for_each_target() {
    let src = "#target(native) { fn plat() -> i32 { 1 } }\n#target(wasm) { fn plat() -> i32 { 2 } }\nfn main() { let x = plat(); }\n";
    both_ok(src);
}

#[test]
fn a_dropped_block_is_parsed_but_not_type_checked() {
    let src = "#target(wasm) { fn broken() -> i32 { let x: bool = 5; x } }\nfn main() {}\n";
    ok(src, "native");
    bad(src, "wasm", "type error");
    let src2 = "#target(native) { fn broken() -> i32 { let x: bool = 5; x } }\nfn main() {}\n";
    ok(src2, "wasm");
    bad(src2, "native", "type error");
}

#[test]
fn syntax_errors_in_a_dropped_block_are_still_reported() {
    // "parsed but dropped": the parser still runs
    bad("#target(wasm) { fn f( { }\nfn main() {}\n", "native", "error");
}

#[test]
fn target_all_is_the_same_as_no_block() {
    both_ok("#target(all) { fn f() -> i32 { 1 } }\nfn main() { let x = f(); }\n");
}

#[test]
fn blocks_work_inside_inline_modules_and_items_keep_their_visibility() {
    let src = "mod m {\n    #target(wasm) { pub fn w() -> i32 { 1 } }\n    #target(native) { pub fn w() -> i32 { 2 } }\n    #target(all) { fn hidden() {} }\n}\nfn main() { let x = m::w(); }\n";
    both_ok(src);
    bad("mod m {\n    #target(all) { fn hidden() {} }\n}\nfn main() { m::hidden(); }\n", "native", "hidden");
}

#[test]
fn item_level_blocks_nest_and_the_outer_one_is_decided_first() {
    // ruling of 2026-12-17: Document 21 §9.2 and §9.14 rule 4 agree, blocks nest at item level too
    let wasm_in_wasm = "#target(wasm) { #target(wasm) { fn w() -> i32 { 1 } } }\nfn main() { #target(wasm) { let x = w(); } }\n";
    both_ok(wasm_in_wasm);
    // `native` inside `wasm` can never be active: dropped silently on both targets (and not type-checked)
    let never = "#target(wasm) { #target(native) { fn n() -> i32 { let x: bool = 5; 1 } } }\nfn main() {}\n";
    both_ok(never);
    // `all` inside either keeps the outer decision
    let all_in = "#target(wasm) { #target(all) { fn a() -> i32 { 1 } } }\n#target(native) { #target(all) { fn a() -> i32 { 2 } } }\nfn main() { let x = a(); }\n";
    both_ok(all_in);
    // nested inside an inline module, and three levels deep
    let in_mod = "mod m {\n    #target(all) { #target(wasm) { #target(all) { pub fn p() -> i32 { 1 } } } }\n    #target(native) { pub fn p() -> i32 { 2 } }\n}\nfn main() { let x = m::p(); }\n";
    both_ok(in_mod);
    // the dropped block hides its names on the other target
    let (s, t) = build_native("#target(wasm) { #target(wasm) { fn w() {} } }\nfn g() { w(); }\nfn main() {}\n");
    assert!(!s && t.contains("unknown function `w`"), "{}", t);
}

#[test]
fn a_module_level_block_holds_items_not_statements() {
    bad("#target(wasm) { let x = 1; }\nfn main() {}\n", "wasm", "holds items only");
}

#[test]
fn target_names_are_checked() {
    bad("#target(arm) { fn f() {} }\nfn main() {}\n", "native", "expected native|wasm|all");
}

// ====================================================================================== statement-level #target

#[test]
fn statements_are_spliced_into_the_enclosing_block_without_a_scope() {
    // a `let` inside the block is visible after it (Document 21 §9.14)
    let src = "fn main() {\n    #target(wasm) { let x = 40; }\n    #target(native) { let x = 41; }\n    let y = x + 1;\n}\n";
    both_ok(src);
    // mutation of an outer variable
    both_ok("fn main() { let mut n = 0; #target(all) { n = n + 1; } let m = n; }\n");
}

#[test]
fn a_dropped_statement_block_is_not_type_checked_and_runs_nothing() {
    let src = "fn main() {\n    #target(wasm) { let x: bool = 5; }\n}\n";
    ok(src, "native");
    bad(src, "wasm", "type error");
}

#[test]
fn a_name_defined_only_under_the_other_target_says_so() {
    let src = "fn main() {\n    #target(wasm) { let x = 1; }\n    let y = x;\n}\n";
    ok(src, "wasm");
    bad(src, "native", "undefined variable `x` (it is defined only under `#target(wasm)`)");
    // a function: the unknown name is reported when building (here for native, whose block is the dropped one)
    let src2 = "fn main() {\n    #target(wasm) { fn helper() -> i32 { 3 } }\n    let y = helper();\n}\n";
    let (s, t) = build_native(src2);
    assert!(!s && t.contains("unknown function `helper`") && t.contains("(it is defined only under `#target(wasm)`)"), "{}", t);
}

#[test]
fn statement_blocks_nest_and_work_in_every_kind_of_body() {
    both_ok("fn main() { #target(all) { #target(wasm) { let a = 1; } #target(native) { let a = 2; } let b = a; } }\n");
    both_ok("fn main() { if true { #target(wasm) { let a = 1; } #target(native) { let a = 2; } let b = a; } }\n");
    both_ok("fn main() { let f = || { #target(wasm) { let a = 1; } #target(native) { let a = 2; } a }; let r = f(); }\n");
    both_ok("fn main() { let mut i = 0; while i < 3 { #target(all) { i = i + 1; } } }\n");
    both_ok("struct S { v: i32 }\nimpl S { fn get(borrow self) -> i32 { #target(all) { let t = self.v; } t } }\nfn main() {}\n");
}

#[test]
fn a_statement_block_cannot_supply_the_tail_expression() {
    bad("fn f() -> i32 { #target(wasm) { 5 } }\nfn main() {}\n", "native", "cannot supply the tail expression");
    // writing the expression after the block is the way
    both_ok("fn f() -> i32 { #target(all) { let x = 1; } 5 }\nfn main() {}\n");
}

#[test]
fn target_cannot_surround_signature_or_layout_elements_or_expressions() {
    let msg = "a layout or signature must not depend on the target; write two functions instead";
    bad("struct S {\n    #target(wasm) a: i32,\n}\nfn main() {}\n", "native", msg);
    bad("enum E {\n    #target(wasm) A,\n    B,\n}\nfn main() {}\n", "native", msg);
    bad("fn f(#target(wasm) a: i32) {}\nfn main() {}\n", "native", msg);
    bad("fn main() { let v = 1; match v {\n    #target(wasm) 1 => {},\n    _ => {},\n} }\n", "native", msg);
    bad("fn main() { let x = #target(wasm) { 5 }; }\n", "native", "`#target` can only surround items or statements");
    bad("fn main() { let x = 1 + #target(wasm) 5; }\n", "native", "`#target` can only surround items or statements");
}

// ====================================================================================== import "js"

#[test]
fn import_js_inside_a_wasm_block_checks_on_wasm_and_is_ignored_on_native() {
    let src = "#target(wasm) {\n    import \"js\" fn consoleLog(message: String);\n    import \"js\" fn nowMs() -> f64;\n    fn logTime() { consoleLog(\"started\"); let t = nowMs(); }\n}\n#target(native) { fn logTime() { println(\"native\"); } }\nfn main() { logTime(); }\n";
    both_ok(src);
}

#[test]
fn import_js_outside_a_wasm_block_is_an_error_on_both_targets() {
    let msg = "`import \"js\"` only exists for the wasm target: put it inside a `#target(wasm)` block";
    let src = "import \"js\" fn f();\nfn main() {}\n";
    bad(src, "native", msg);
    bad(src, "wasm", msg);
    bad("#target(all) { import \"js\" fn f(); }\nfn main() {}\n", "wasm", msg);
    bad("#target(native) { import \"js\" fn f(); }\nfn main() {}\n", "native", msg);
    // also inside a module of a wasm block
    bad("#target(wasm) { mod m { import \"js\" fn f(); } }\nfn main() {}\n", "wasm", msg);
}

#[test]
fn import_js_namespaces_and_async_forms_parse() {
    let src = "#target(wasm) {\n    import \"js:console\" fn log(s: String);\n    import \"js:Math\" fn sqrt(x: f64) -> f64;\n    import \"js\" async fn fetchText(url: String) -> String;\n    import \"js:window\" async fn load(id: i32) -> Result<i32, String>;\n}\nfn main() { #target(wasm) { log(\"x\"); let r = sqrt(4.0); } }\n";
    both_ok(src);
}

#[test]
fn import_js_syntax_errors() {
    bad("#target(wasm) { import \"node\" fn f(); }\nfn main() {}\n", "wasm", "unknown import namespace \"node\"");
    bad("#target(wasm) { import \"js:\" fn f(); }\nfn main() {}\n", "wasm", "unknown import namespace \"js:\"");
    bad("#target(wasm) { import \"js:a.b\" fn f(); }\nfn main() {}\n", "wasm", "unknown import namespace \"js:a.b\"");
    bad("#target(wasm) { import \"js\" fn f() {} }\nfn main() {}\n", "wasm", "has no body");
    bad("#target(wasm) { import \"js\" struct S; }\nfn main() {}\n", "wasm", "must be followed by `fn`");
    bad("fn main() { import \"js\" fn f(); }\n", "wasm", "only allowed at module level");
}

#[test]
fn the_package_import_form_is_unchanged() {
    // `import name;` (a package) still parses: only a string literal after `import` makes it the js form
    bad("import kit;\nfn main() {}\n", "native", "kit");
}

#[test]
fn import_js_types_follow_the_boundary_rules() {
    let pre = "#target(wasm) {\n";
    let post = "\n}\nfn main() {}\n";
    ok(&format!("{}import \"js\" fn f(a: i32, b: [f64], c: String, d: Option<i32>, e: (i32, String)) -> Result<i32, String>;{}", pre, post), "wasm");
    bad(&format!("{}import \"js\" fn f(a: &str);{}", pre, post), "wasm", "`import \"js\"` functions cannot use `&str` here");
    bad(&format!("{}import \"js\" fn f<T>(a: T);{}", pre, post), "wasm", "cannot be generic");
    bad(&format!("{}import \"js\" fn f(a: i32 = 3);{}", pre, post), "wasm", "default parameter values");
    bad(&format!("{}import \"js\" fn f(borrow a: String);{}", pre, post), "wasm", "cannot take `borrow` parameters");
}

// ====================================================================================== export

#[test]
fn export_compiles_as_an_ordinary_function_on_native() {
    let d = common::TempDir::new("p15m0e");
    write(&d.path, "e.mtn", "export fn add(a: i32, b: i32) -> i32 { a + b }\npub export fn twice(x: i32) -> i32 { add(x, x) }\nfn main() { println(twice(21)); }\n");
    let o = mtnc().arg("run").arg(d.path.join("e.mtn")).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "42\n");
    let o = mtnc().arg("check").arg(d.path.join("e.mtn")).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn export_async_is_accepted_and_export_needs_a_function() {
    both_ok("export async fn slow(x: i32) -> i32 { x }\npub export async fn slow2(x: i32) -> Result<i32, String> { Ok(x) }\nfn main() {}\n");
    bad("export struct S { a: i32 }\nfn main() {}\n", "native", "`export` can only be written before `fn` or `async fn`");
    bad("fn main() { export fn f() {} }\n", "native", "only allowed on a function at module level");
}

#[test]
fn export_rules_generic_generator_borrow_default_variadic() {
    bad("export fn f<T>(x: T) {}\nfn main() {}\n", "native", "`export` functions cannot be generic: `f`");
    bad("export fn g() -> Generator<i32> { yield 1; }\nfn main() {}\n", "native", "cannot be generators");
    bad("export fn f(borrow s: String) {}\nfn main() {}\n", "native", "cannot take `borrow` parameters: parameter `s` of `f`");
    bad("export fn f(borrow mut s: String) {}\nfn main() {}\n", "wasm", "cannot take `borrow` parameters");
    bad("export fn f(a: i32 = 1) {}\nfn main() {}\n", "native", "cannot have default parameter values");
    bad("export fn f(...xs: i32) {}\nfn main() {}\n", "native", "cannot have variadic parameters");
}

#[test]
fn export_names_are_unique_across_modules_and_both_places_are_named() {
    let src = "export fn dup() {}\nmod m {\n    pub export fn dup() {}\n}\nfn main() {}\n";
    bad(src, "native", "the export name `dup` is used twice: first at 1:");
    let (_, t) = check_t(src, "wasm");
    assert!(t.contains("again here") && t.contains("--> 3:"), "{}", t);
}

#[test]
fn exports_of_dependencies_are_not_re_exported_and_do_not_clash() {
    let d = common::TempDir::new("p15m0dep");
    write(&d.path, "kit/mountain.toml", "[package]\nname = \"kit\"\nversion = \"0.1.0\"\n");
    write(&d.path, "kit/lib.mtn", "pub export fn dup() -> i32 { 7 }\npub export fn other() {}\n");
    write(&d.path, "app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nkit = { path = \"../kit\" }\n");
    write(&d.path, "app/main.mtn", "import kit;\nexport fn dup() -> i32 { kit::dup() }\nfn main() { let x = dup(); }\n");
    for t in ["native", "wasm"] {
        let o = mtnc().arg("check").arg(d.path.join("app")).args(["--target", t]).output().unwrap();
        assert!(o.status.success(), "{}: {}", t, text(&o));
    }
}

#[test]
fn export_rules_apply_to_library_packages_and_nested_module_names_are_plain() {
    let d = common::TempDir::new("p15m0lib");
    write(&d.path, "mountain.toml", "[package]\nname = \"lib1\"\nversion = \"0.1.0\"\n");
    write(&d.path, "lib.mtn", "pub export fn top() -> i32 { 1 }\n");
    write(&d.path, "util.mtn", "pub export fn top() -> i32 { 2 }\n");
    let o = mtnc().arg("check").arg(&d.path).args(["--target", "wasm"]).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("the export name `top` is used twice"), "{}", text(&o));
    write(&d.path, "util.mtn", "pub export fn other() -> i32 { 2 }\n");
    let o = mtnc().arg("check").arg(&d.path).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

// ====================================================================================== boundary types

#[test]
fn every_boundary_type_of_section_9_12_is_accepted() {
    let src = "\
pub struct Point { pub x: f64, pub y: f64 }
pub struct Pair<A, B> { pub a: A, pub b: B }
pub struct Wrapper { pub p: Point, pub tags: [String], pub maybe: Option<Point> }
pub enum Color { Red, Green }
pub enum Shape { Circle(f64), Rect(f64, f64), Empty }
export fn nums(a: i8, b: i16, c: i32, d: i64, e: i128, f: u8, g: u16, h: u32, i: u64, j: u128, k: isize, l: usize, m: f32, n: f64) -> f64 { n }
export fn text(s: String, b: bool, c: char) -> String { s }
export fn nothing() {}
export fn arrays(a: [f64], b: [i32; 4], c: [String], d: [Point]) -> [u8] { [1] }
export fn tuples(t: (i32, String, bool)) -> (i32, i32) { (1, 2) }
export fn opt(o: Option<String>) -> Option<i32> { None }
export fn res(x: i32) -> Result<i32, String> { Ok(x) }
export fn unit_res() -> Result<(), String> { Ok(()) }
export fn structs(p: Point, w: Wrapper) -> Pair<i32, String> { Pair { a: 1, b: String::new() } }
export fn enums(c: Color, s: Shape) -> Shape { s }
export fn boxed(b: Box<Point>) -> Box<i32> { Box::new(1) }
export fn callback(f: fn(i32) -> i32, g: fn(String)) -> i32 { f(1) }
fn main() {}
";
    // the checks of this milestone are the boundary rules; whatever else the type checker says about the bodies is
    // reported by the same command, so keep the bodies trivial and look only for boundary messages
    let (_, t) = check_t(src, "wasm");
    assert!(!t.contains("cannot use"), "{}", t);
}

#[test]
fn rejected_boundary_types_name_the_type_and_the_reason() {
    let msg = |ty: &str| format!("`export` functions cannot use `{}` here", ty);
    bad("export fn f(s: &str) {}\nfn main() {}\n", "native", &msg("&str"));
    bad("export fn f(s: &String) {}\nfn main() {}\n", "native", "references (`borrow`, `&`) cannot cross the boundary");
    bad("export fn f(p: *mut i32) {}\nfn main() {}\n", "native", "raw pointers cannot cross the boundary");
    bad("export fn f(o: Option<Option<i32>>) {}\nfn main() {}\n", "native", "the JavaScript side cannot tell them apart");
    bad("export fn f(o: Option<()>) {}\nfn main() {}\n", "native", "the JavaScript side cannot tell them apart");
    bad("export fn f(r: Result<i32, String>) {}\nfn main() {}\n", "native", "`Result` is only allowed as the return type");
    bad("export fn f() -> Option<Result<i32, String>> { None }\nfn main() {}\n", "native", "`Result` is only allowed as the return type");
    bad("export fn f(r: Rc<i32>) {}\nfn main() {}\n", "native", "reference-counted pointer");
    bad("export fn f(r: Arc<i32>) {}\nfn main() {}\n", "native", "reference-counted pointer");
    bad("export fn f(v: Vec<i32>) {}\nfn main() {}\n", "native", "Phase 16");
    bad("export fn f(v: HashMap<String, i32>) {}\nfn main() {}\n", "native", "Phase 16");
    bad("export fn f(t: (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)) {}\nfn main() {}\n", "native", "more than 12 elements");
    bad("export fn f() -> fn(i32) -> i32 { |x| x }\nfn main() {}\n", "native", "function values can only be parameters");
    bad("export fn f(x: Mystery) {}\nfn main() {}\n", "native", "is not a boundary type");
}

#[test]
fn struct_and_enum_boundary_rules() {
    bad("pub struct S { x: i32 }\nexport fn f(s: S) {}\nfn main() {}\n", "native", "exported type `S` has a private field `x`");
    bad("pub struct S { pub x: i32, y: i32 }\nexport fn f() -> S { S { x: 1, y: 2 } }\nfn main() {}\n", "wasm", "private field `y`");
    bad("pub struct N { pub next: Option<Box<N>> }\nexport fn f(n: N) {}\nfn main() {}\n", "native", "`N` contains itself (N -> N)");
    bad("pub struct A { pub b: B }\npub struct B { pub a: Box<A> }\nexport fn f(a: A) {}\nfn main() {}\n", "native", "contains itself (A -> B -> A)");
    bad("pub struct S { pub r: Result<i32, String> }\nexport fn f(s: S) {}\nfn main() {}\n", "native", "field `r` of `S`");
    bad("pub enum E { A(Rc<i32>) }\nexport fn f(e: E) {}\nfn main() {}\n", "native", "variant `A` of `E`");
    bad("pub struct W<T> { pub v: T }\nexport fn f(w: W<&str>) {}\nfn main() {}\n", "native", "field `v` of `W`");
    ok("pub struct W<T> { pub v: T }\nexport fn f(w: W<i32>) -> i32 { w.v }\nfn main() {}\n", "wasm");
}

#[test]
fn import_and_export_rules_ignore_dependencies_but_check_the_root_package() {
    let d = common::TempDir::new("p15m0root");
    write(&d.path, "kit/mountain.toml", "[package]\nname = \"kit\"\nversion = \"0.1.0\"\n");
    // a dependency may declare anything: only the root package's exports are exports
    write(&d.path, "kit/lib.mtn", "pub export fn bad(s: &str) {}\n");
    write(&d.path, "app/mountain.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nkit = { path = \"../kit\" }\n");
    write(&d.path, "app/main.mtn", "import kit;\nfn main() {}\n");
    let o = mtnc().arg("check").arg(d.path.join("app")).args(["--target", "wasm"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

// ====================================================================================== regression of the old gates

#[test]
fn the_old_export_gate_is_gone() {
    let (_, t) = check_t("export fn f() {}\nfn main() {}\n", "native");
    assert!(!t.contains("Phase 15"), "{}", t);
}

// ====================================================================================== M0 follow-up (manager, 2026-12-17)

/// The `error:` lines of a failed `mtnc check` of `src`.
fn errors_of(src: &str, target: &str) -> Vec<String> {
    let (success, t) = check_t(src, target);
    assert!(!success, "expected a failure:\n{}", t);
    t.lines().filter(|l| l.starts_with("error:")).map(|l| l.to_string()).collect()
}

#[test]
fn export_on_a_method_is_one_clear_error() {
    let msg = "`export` marks a free function only: `m` is a method or handler; write a free function that calls it (Document 21 §9.3)";
    for src in [
        "struct S { v: i32 }\nimpl S { export fn m(self) -> i32 { 1 } }\nfn main() {}\n",
        "struct S { v: i32 }\nimpl S { pub export fn m(self) -> i32 { 1 } }\nfn main() {}\n",
        "struct S { v: i32 }\ntrait T { fn m(self); }\nimpl T for S { export async fn m(self) {} }\nfn main() {}\n",
        "trait T { export fn m(self) -> i32; }\nfn main() {}\n",
        "actor A { export on m() {} }\nfn main() {}\n",
    ] {
        for target in ["native", "wasm"] {
            let e = errors_of(src, target);
            assert_eq!(e.len(), 1, "{:?} for {}", e, src);
            assert!(e[0].starts_with(&format!("error: {}", msg)), "{:?}", e);
        }
    }
}

#[test]
fn one_mistake_gives_exactly_one_error() {
    let cases: [(&str, &str); 3] = [
        ("#target(wasm) { import \"foo\" fn now() -> f64; }\nfn main() {}\n", "error: unknown import namespace \"foo\""),
        ("struct S { #target(wasm) { a: i32 } b: i32 }\nfn main() {}\n", "error: a layout or signature must not depend on the target; write two functions instead"),
        ("fn main() { let v = #target(wasm) { 1 }; println(v); }\n", "error: `#target` can only surround items or statements"),
    ];
    for (src, start) in cases {
        for target in ["native", "wasm"] {
            let e = errors_of(src, target);
            assert_eq!(e.len(), 1, "{:?} for {}", e, src);
            assert!(e[0].starts_with(start), "{:?}", e);
            assert!(!e[0].contains("at module level"), "{:?}", e);
        }
    }
}

#[test]
fn a_parse_error_inside_an_item_does_not_hide_the_next_item() {
    // the recovery skips to the end of the broken item and goes on: a second, independent mistake is still found
    let src = "struct S { #target(wasm) { a: i32 } b: i32 }\nfn ok() {}\nfn main() { let v = #target(wasm) { 1 }; }\n";
    let e = errors_of(src, "native");
    assert_eq!(e.len(), 2, "{:?}", e);
}
