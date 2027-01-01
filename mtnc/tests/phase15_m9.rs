//! Phase 15 M9 (final): tests for the rules of Document 21 §9 that had no test of their own, and the guard that the
//! requirement → test matrix of `PROGRESS.md` names only tests that exist.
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

fn build_wasm(t: &common::TempDir, name: &str, src: &str) -> PathBuf {
    let f = t.path.join(format!("{name}.mtn"));
    fs::write(&f, src).unwrap();
    let o = t.path.join(format!("out_{name}"));
    let r = mtnc().arg("build").arg(&f).args(["--target", "wasm", "-o"]).arg(&o).output().unwrap();
    assert!(r.status.success(), "{}", text(&r));
    o
}

#[test]
fn in_a_browser_the_output_goes_through_console_log_and_console_error_line_by_line() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m9browser");
    let o = build_wasm(&t, "talk", "fn main() {\n    print(\"par\");\n    println(\"tial\");\n    println(\"second line\");\n    eprintln(\"to stderr\");\n    print(\"no newline at the end\");\n}\n");
    // Node is made to look like a browser: no `process`, and a `fetch` that serves the module
    let script = format!(
        r#"import fs from "node:fs";
import {{ fileURLToPath }} from "node:url";
const real = globalThis.process;
const log = [], err = [];
console.log = (l) => log.push(l);
console.error = (l) => err.push(l);
globalThis.fetch = async (u) => new Response(fs.readFileSync(fileURLToPath(u)), {{ headers: {{ "content-type": "application/wasm" }} }});
Object.defineProperty(globalThis, "process", {{ value: undefined, configurable: true }});
const m = await import("file://{}/talk.js");
const code = await (await m.instantiate()).run();
Object.defineProperty(globalThis, "process", {{ value: real, configurable: true }});
real.stdout.write(JSON.stringify({{ log, err, code }}) + "\n");
"#,
        o.display()
    );
    fs::write(t.path.join("b.mjs"), script).unwrap();
    let r = Command::new("node").arg(t.path.join("b.mjs")).output().unwrap();
    assert!(r.status.success(), "{}", text(&r));
    let got = out(&r);
    assert!(got.contains(r#""log":["partial","second line","no newline at the end"]"#), "{got}");
    assert!(got.contains(r#""err":["to stderr"]"#), "{got}");
    assert!(got.contains(r#""code":0"#), "{got}");
}

#[test]
fn pin_to_core_is_a_no_op_on_wasm_and_the_program_prints_the_same() {
    if !wasm_ready() {
        return;
    }
    let t = common::TempDir::new("m9pin");
    let f = t.path.join("pin.mtn");
    fs::write(&f, "fn main() {\n    pinToCore(0);\n    println(\"pinned\");\n}\n").unwrap();
    let n = mtnc().arg("run").arg(&f).output().unwrap();
    let w = mtnc().arg("run").arg(&f).args(["--target", "wasm"]).output().unwrap();
    assert!(n.status.success() && w.status.success(), "{} {}", text(&n), text(&w));
    assert_eq!(out(&n), "pinned\n");
    assert_eq!(out(&w), "pinned\n");
}

#[test]
fn the_threads_flag_is_a_clear_error_naming_phase_22() {
    let t = common::TempDir::new("m9thr");
    let f = t.path.join("h.mtn");
    fs::write(&f, "fn main() { println(\"x\"); }\n").unwrap();
    let o = mtnc().arg("build").arg(&f).args(["--target", "wasm", "--threads"]).output().unwrap();
    assert!(!o.status.success());
    let all = text(&o);
    assert!(all.contains("Phase 22"), "{all}");
    assert!(!all.contains("panicked"), "{all}");
}

// ---------------------------------------------------------------------------------------------------------------
// the matrix guard
// ---------------------------------------------------------------------------------------------------------------

fn all_test_fns() -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    fn walk(dir: &Path, set: &mut std::collections::HashSet<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, set);
            } else if p.extension().map_or(false, |x| x == "rs") {
                let s = fs::read_to_string(&p).unwrap();
                let mut prev_test = false;
                for line in s.lines() {
                    let t = line.trim();
                    if t == "#[test]" {
                        prev_test = true;
                        continue;
                    }
                    if prev_test {
                        if let Some(r) = t.strip_prefix("fn ") {
                            set.insert(r.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap().to_string());
                        }
                        if !t.starts_with("#[") {
                            prev_test = false;
                        }
                    }
                }
            }
        }
    }
    walk(&manifest_dir().join("tests"), &mut set);
    set
}

#[test]
fn every_test_named_in_the_requirement_matrix_exists() {
    let progress = fs::read_to_string(manifest_dir().parent().unwrap().join("PROGRESS.md")).unwrap();
    let a = progress.find("<!-- M9-MATRIX-BEGIN -->").expect("the matrix markers are missing from PROGRESS.md");
    let b = progress.find("<!-- M9-MATRIX-END -->").expect("the matrix end marker is missing");
    let matrix = &progress[a..b];
    let tests = all_test_fns();
    let mut named = 0;
    let mut rows = 0;
    let mut missing = Vec::new();
    for line in matrix.lines().filter(|l| l.starts_with("| ")) {
        if line.starts_with("| Rule") || line.starts_with("|---") {
            continue;
        }
        rows += 1;
        let mut row_named = 0;
        let parts: Vec<&str> = line.split('`').collect();
        for (i, p) in parts.iter().enumerate() {
            if i % 2 == 1 && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') && p.contains('_') {
                named += 1;
                row_named += 1;
                if !tests.contains(*p) {
                    missing.push(format!("{p} (row: {})", line.chars().take(40).collect::<String>()));
                }
            }
        }
        assert!(row_named > 0 || line.contains("not testable"), "a matrix row names no test and says it is not testable: {line}");
    }
    assert!(rows >= 60, "the matrix has only {rows} rows");
    assert!(named >= 100, "the matrix names only {named} tests");
    assert!(missing.is_empty(), "the matrix names tests that do not exist:\n{}", missing.join("\n"));
}
