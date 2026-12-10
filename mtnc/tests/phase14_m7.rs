//! Phase 14 M7 (final): the banner, rules of Document 15 §8 / Document 23 §17.18 that had no test of their own,
//! the guard that every test named in the PROGRESS.md matrix exists, and the check that the tests leave no
//! temporary directory behind.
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

fn manifest(name: &str, version: &str, deps: &str) -> String {
    format!("[package]\nname = \"{}\"\nversion = \"{}\"\n\n[dependencies]\n{}\n", name, version, deps)
}

// ====================================================================================== banner

#[test]
fn the_version_banner_names_phase_14() {
    for flag in ["--version", "-V"] {
        let o = mtnc().arg(flag).output().unwrap();
        assert!(o.status.success());
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "mtnc 1.0.0-dev (Phase 14 — modules and packages)");
    }
    let readme = fs::read_to_string(root().parent().unwrap().join("README.md")).unwrap();
    assert!(readme.contains("mtnc 1.0.0-dev (Phase 14 — modules and packages)"));
}

// ====================================================================================== rules that had no own test

/// Document 15 §8.6a: every file module of a dependency is reachable by path (file modules are implicitly `pub`);
/// only an inline `mod` can be hidden by leaving out `pub`.
#[test]
fn r8_6a_file_modules_of_a_dependency_are_reachable_and_only_inline_mods_can_be_hidden() {
    let d = common::TempDir::new("p14m7a");
    write(&d.path, "dep/mountain.toml", &manifest("dep", "1.0.0", ""));
    write(&d.path, "dep/lib.mtn", "pub fn root() -> i32 { 1 }\nmod hidden { pub fn h() -> i32 { 2 } }\npub mod shown { pub fn s() -> i32 { 3 } }\n");
    write(&d.path, "dep/shapes/sq.mtn", "pub fn make() -> i32 { 4 }\n");
    write(&d.path, "dep/plain.mtn", "pub fn p() -> i32 { 5 }\n");
    write(&d.path, "app/mountain.toml", &manifest("app", "0.1.0", "dep = { path = \"../dep\" }"));
    write(&d.path, "app/main.mtn", "import dep;\nfn main() { println(dep::root() + dep::shapes::sq::make() + dep::shown::s() + dep::plain::p()); }\n");
    let o = mtnc().arg("run").arg(d.path.join("app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "13\n", "{}", text(&o));
    write(&d.path, "app/main.mtn", "import dep;\nfn main() { println(dep::hidden::h()); }\n");
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(d.path.join("app")).output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
        assert!(text(&o).contains("the module `hidden` is private to the root module of package `dep`"), "{}", text(&o));
    }
}

/// Document 23 §17.18: parameter and variable names are not restricted at the lexical level.
#[test]
fn r17_18_parameters_and_variables_may_carry_keyword_names() {
    let d = common::TempDir::new("p14m7b");
    write(&d.path, "main.mtn", "fn f(index: i32, state: i32, align: i32, table: i32) -> i32 {\n    let message = index + state;\n    let from = align + table;\n    message + from\n}\nfn main() { println(f(1, 2, 3, 4)); }\n");
    let o = mtnc().arg("run").arg(d.path.join("main.mtn")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "10\n", "{}", text(&o));
}

/// Document 15 §8.3: `use` of another file in a loose single file says to create a `mountain.toml`.
#[test]
fn r8_3_a_loose_file_cannot_use_another_file_and_says_to_create_a_manifest() {
    let d = common::TempDir::new("p14m7c");
    write(&d.path, "user.mtn", "pub struct U { pub a: i32 }\n");
    write(&d.path, "main.mtn", "use user::U;\nfn main() {}\n");
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(d.path.join("main.mtn")).output().unwrap();
        assert!(!o.status.success(), "{}", cmd);
        assert!(text(&o).contains("create a `mountain.toml`") && text(&o).contains("Document 15 §8.3"), "{}", text(&o));
    }
}

/// Document 15 §8.1: a directory or file that cannot be a module name is an error naming it; other file kinds in a
/// module directory are ignored.
#[test]
fn r8_1_bad_directory_and_file_names_are_errors_and_other_files_are_ignored() {
    let d = common::TempDir::new("p14m7d");
    write(&d.path, "mountain.toml", &manifest("p", "0.1.0", ""));
    write(&d.path, "main.mtn", "fn main() {}\n");
    write(&d.path, "dir/x.mtn", "pub fn a() {}\n");
    write(&d.path, "dir/notes.txt", "not a module\n");
    let o = mtnc().arg("check").arg(&d.path).arg("--locked").output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    write(&d.path, "Bad_Dir/y.mtn", "pub fn a() {}\n");
    for cmd in ["check", "build"] {
        let o = mtnc().arg(cmd).arg(&d.path).output().unwrap();
        assert!(!o.status.success());
        assert!(text(&o).contains("the directory") && text(&o).contains("cannot be a module") && text(&o).contains("rename it to `bad_dir`"), "{}", text(&o));
    }
}

/// Document 15 §8.9: a package without dependencies has no lock file, so `--locked` has nothing to check.
#[test]
fn r8_9_locked_on_a_package_without_dependencies_does_nothing() {
    let d = common::TempDir::new("p14m7e");
    write(&d.path, "mountain.toml", &manifest("p", "0.1.0", ""));
    write(&d.path, "main.mtn", "fn main() { println(1); }\n");
    let o = mtnc().arg("run").arg(&d.path).arg("--locked").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "1\n", "{}", text(&o));
    assert!(!d.path.join("mountain.lock").exists());
}

/// Document 15 §8.7: the `[targets]` and `edition` keys.
#[test]
fn r8_7_edition_and_targets_are_validated() {
    let d = common::TempDir::new("p14m7f");
    write(&d.path, "main.mtn", "fn main() {}\n");
    write(&d.path, "mountain.toml", "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2026\"\n\n[targets]\nnative = true\nwasm = true\n");
    assert!(mtnc().arg("check").arg(&d.path).output().unwrap().status.success());
    write(&d.path, "mountain.toml", "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2025\"\n");
    let o = mtnc().arg("check").arg(&d.path).output().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("unsupported edition \"2025\"; the only edition is \"2026\""), "{}", text(&o));
    write(&d.path, "mountain.toml", "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\n[targets]\nlinux = true\n");
    let o = mtnc().arg("check").arg(&d.path).output().unwrap();
    assert!(!o.status.success(), "{}", text(&o));
}

// ====================================================================================== the matrix guard

/// Every `` `file::test` `` named in the requirement matrix of PROGRESS.md must be a test that exists.
#[test]
fn every_test_named_in_the_progress_matrix_exists() {
    let progress = fs::read_to_string(root().parent().unwrap().join("PROGRESS.md")).unwrap();
    let start = progress.find("#### Requirement-to-test matrix").expect("the matrix section is missing from PROGRESS.md");
    let end = progress[start..].find("#### End of the matrix").expect("the matrix has no end marker") + start;
    let section = &progress[start..end];
    let mut checked = 0;
    let mut missing = Vec::new();
    let mut rest = section;
    while let Some(i) = rest.find('`') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('`') else { break };
        let tok = &after[..j];
        rest = &after[j + 1..];
        let Some((file, name)) = tok.split_once("::") else { continue };
        if !file.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/' || c == '.') || file.is_empty() {
            continue;
        }
        let path = if file.ends_with(".rs") { root().join(file) } else { root().join("tests").join(format!("{}.rs", file)) };
        if !path.exists() {
            continue; // not a test reference (e.g. a Rust path in prose)
        }
        let src = fs::read_to_string(&path).unwrap();
        let needle = format!("fn {}(", name);
        if !src.contains(&needle) {
            missing.push(tok.to_string());
        }
        checked += 1;
    }
    assert!(missing.is_empty(), "tests named in the matrix that do not exist: {:?}", missing);
    assert!(checked >= 150, "the matrix names too few tests ({})", checked);
}

/// Every rule heading of Document 15 §8 appears in the matrix.
#[test]
fn the_matrix_has_a_row_for_every_rule_of_document_15_section_8() {
    let progress = fs::read_to_string(root().parent().unwrap().join("PROGRESS.md")).unwrap();
    let start = progress.find("#### Requirement-to-test matrix").unwrap();
    let end = progress[start..].find("#### End of the matrix").unwrap() + start;
    let section = &progress[start..end];
    for rule in ["8.1", "8.2", "8.3", "8.4", "8.5", "8.6", "8.6a", "8.7", "8.8", "8.9", "8.10", "8.10a", "8.11", "8.12", "8.13", "8.14", "8.15", "17.18"] {
        assert!(section.contains(&format!("| {} |", rule)), "no matrix row for rule {}", rule);
    }
    assert!(section.contains("Exit criterion 1") && section.contains("Exit criterion 2"));
}

// ====================================================================================== temporary directories

/// Register 121: a test that uses the shared helper leaves nothing behind, a failing one keeps its directory.
#[test]
fn the_shared_helper_removes_directories_after_a_passing_test_and_keeps_them_after_a_failing_one() {
    let kept = std::thread::spawn(|| {
        let d = common::unique_dir("p14m7_kept");
        let p = d.clone();
        let r = std::panic::catch_unwind(|| panic!("a failing test"));
        assert!(r.is_err());
        // the panic hook marked this thread as failed: the directory must survive the end of the thread
        p
    })
    .join()
    .unwrap();
    assert!(kept.is_dir(), "a failed test must keep its directory: {}", kept.display());
    fs::remove_dir_all(&kept).unwrap();
    let gone = std::thread::spawn(|| common::unique_dir("p14m7_gone")).join().unwrap();
    assert!(!gone.exists(), "a passing test must remove its directory: {}", gone.display());
}
