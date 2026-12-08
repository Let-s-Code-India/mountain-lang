//! Phase 14 M5: git dependencies (Document 15 §8.7, §8.9, §8.10). Every repository is created by the test itself
//! with the system `git` in a unique temporary directory and used through a plain path or a `file://` URL; there is
//! no network access. Each test gives its `mtnc` subprocesses its own `MTN_HOME` (the cache), never a process-wide
//! environment change. Directories are removed after a passing test and kept after a failing one.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    t: common::TempDir,
}

impl Env {
    fn new() -> Env {
        Env { t: common::TempDir::new("p14m5") }
    }
    fn root(&self) -> &Path {
        &self.t.path
    }
    fn home(&self) -> PathBuf {
        self.root().join("home")
    }
    fn app(&self) -> PathBuf {
        self.root().join("app")
    }
    fn repo(&self, name: &str) -> PathBuf {
        self.root().join("repos").join(name)
    }
    fn url(&self, name: &str) -> String {
        self.repo(name).display().to_string()
    }
    fn put(&self, rel: &str, text: &str) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    /// `mtnc <cmd> <app> [extra]` with this environment's cache.
    fn mtnc(&self, cmd: &str, extra: &[&str]) -> Output {
        self.mtnc_dir(cmd, &self.app(), extra)
    }
    fn mtnc_dir(&self, cmd: &str, dir: &Path, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mtnc"))
            .arg(cmd)
            .arg(dir)
            .args(extra)
            .env("MTN_HOME", self.home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
    }
    fn lock(&self) -> String {
        fs::read_to_string(self.app().join("mountain.lock")).unwrap_or_default()
    }
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

/// Runs git in `dir` with a configuration that does not depend on the machine.
fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git must be installed to run these tests");
    assert!(o.status.success(), "git {:?} failed: {}", args, text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Creates (first call) or updates a repository: writes the files, commits, returns the commit id.
fn commit(env: &Env, name: &str, files: &[(&str, &str)], msg: &str) -> String {
    let dir = env.repo(name);
    if !dir.join(".git").exists() {
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
    }
    for (f, t) in files {
        let p = dir.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, t).unwrap();
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", msg]);
    git(&dir, &["rev-parse", "HEAD"])
}

fn lib_manifest(name: &str, version: &str, deps: &str) -> String {
    format!("[package]\nname = \"{}\"\nversion = \"{}\"\n\n[dependencies]\n{}\n", name, version, deps)
}

/// A library `glib` whose `v()` returns `n`.
fn glib_files(n: i32, version: &str) -> Vec<(String, String)> {
    vec![("mountain.toml".to_string(), lib_manifest("glib", version, "")), ("lib.mtn".to_string(), format!("pub fn v() -> i32 {{ return {}; }}\n", n))]
}

fn commit_glib(env: &Env, n: i32, version: &str) -> String {
    let f = glib_files(n, version);
    let r: Vec<(&str, &str)> = f.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    commit(env, "glib", &r, &format!("glib {}", n))
}

fn app_with(env: &Env, dep_line: &str) {
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", dep_line));
    env.put("app/main.mtn", "import glib;\nfn main() { println(glib::v()); }\n");
}

fn out_of(env: &Env, extra: &[&str]) -> String {
    let o = env.mtnc("run", extra);
    assert!(o.status.success(), "run failed:\n{}", text(&o));
    String::from_utf8_lossy(&o.stdout).to_string()
}

/// `check` and `build` must both fail and mention every needle; the cache path must not appear.
fn rejects(env: &Env, extra: &[&str], needles: &[&str]) -> String {
    let mut first = String::new();
    for cmd in ["check", "build"] {
        let o = env.mtnc(cmd, extra);
        let all = text(&o);
        assert!(!o.status.success(), "{} should fail:\n{}", cmd, all);
        for n in needles {
            assert!(all.contains(n), "{}: expected `{}` in:\n{}", cmd, n, all);
        }
        assert!(!all.contains(env.home().to_str().unwrap()), "{}: the cache path must not appear:\n{}", cmd, all);
        if first.is_empty() {
            first = all;
        }
    }
    first
}

// ====================================================================================== selectors

#[test]
fn default_branch_is_used_without_a_selector() {
    let env = Env::new();
    let c = commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains(&format!("source = \"git+{}#{}\"", env.url("glib"), c)), "{}", env.lock());
}

#[test]
fn a_branch_a_tag_and_a_rev_select_their_commits() {
    let env = Env::new();
    let c1 = commit_glib(&env, 1, "1.0.0");
    git(&env.repo("glib"), &["tag", "v1"]);
    git(&env.repo("glib"), &["tag", "-a", "v1-annotated", "-m", "release"]);
    git(&env.repo("glib"), &["branch", "stable"]);
    let c2 = commit_glib(&env, 2, "1.1.0");
    git(&env.repo("glib"), &["tag", "v2"]);
    let url = env.url("glib");
    // tag
    app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"v1\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains(&format!("git+{}?tag=v1#{}", url, c1)), "{}", env.lock());
    // annotated tag: the lock records the commit, not the tag object
    app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"v1-annotated\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains(&format!("git+{}?tag=v1-annotated#{}", url, c1)), "{}", env.lock());
    // branch (the default branch `main` is at the second commit, `stable` at the first)
    app_with(&env, &format!("glib = {{ git = \"{}\", branch = \"main\" }}", url));
    assert_eq!(out_of(&env, &[]), "2\n");
    app_with(&env, &format!("glib = {{ git = \"{}\", branch = \"stable\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains(&format!("?branch=stable#{}", c1)), "{}", env.lock());
    // full rev
    app_with(&env, &format!("glib = {{ git = \"{}\", rev = \"{}\" }}", url, c2));
    assert_eq!(out_of(&env, &[]), "2\n");
    assert!(env.lock().contains(&format!("?rev={}#{}", c2, c2)), "{}", env.lock());
}

#[test]
fn an_abbreviated_rev_is_resolved_and_the_lock_stores_the_full_commit() {
    let env = Env::new();
    let c1 = commit_glib(&env, 1, "1.0.0");
    commit_glib(&env, 2, "1.0.0");
    let short = &c1[..8];
    app_with(&env, &format!("glib = {{ git = \"{}\", rev = \"{}\" }}", env.url("glib"), short));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains(&format!("?rev={}#{}", short, c1)), "{}", env.lock());
    // pinned: a second run works with the origin gone
    fs::remove_dir_all(env.repo("glib")).unwrap();
    assert_eq!(out_of(&env, &["--locked"]), "1\n");
}

#[test]
fn file_url_form_works() {
    let env = Env::new();
    commit_glib(&env, 7, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"file://{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "7\n");
}

// ====================================================================================== the lock pins

#[test]
fn the_lock_pins_a_branch_until_the_manifest_entry_changes() {
    let env = Env::new();
    let c1 = commit_glib(&env, 1, "1.0.0");
    let url = env.url("glib");
    app_with(&env, &format!("glib = {{ git = \"{}\", branch = \"main\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    let lock1 = env.lock();
    // the branch moves
    let c2 = commit_glib(&env, 2, "1.0.0");
    assert_ne!(c1, c2);
    assert_eq!(out_of(&env, &[]), "1\n", "the build must stay on the pinned commit");
    assert_eq!(env.lock(), lock1, "an unchanged entry leaves the lock alone");
    assert_eq!(out_of(&env, &["--locked"]), "1\n");
    // the entry changes (a rev now): re-resolved and the lock rewritten
    app_with(&env, &format!("glib = {{ git = \"{}\", rev = \"{}\" }}", url, c2));
    assert_eq!(out_of(&env, &[]), "2\n");
    assert!(env.lock().contains(&format!("#{}", c2)), "{}", env.lock());
    // back to the branch: the lock entry no longer matches (selector differs), so it resolves again, to the new tip
    app_with(&env, &format!("glib = {{ git = \"{}\", branch = \"main\" }}", url));
    assert_eq!(out_of(&env, &[]), "2\n");
}

#[test]
fn a_changed_selector_is_refused_with_locked_naming_the_difference() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    git(&env.repo("glib"), &["tag", "v1"]);
    git(&env.repo("glib"), &["tag", "v1b"]);
    let url = env.url("glib");
    app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"v1\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    let before = env.lock();
    app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"v1b\" }}", url));
    rejects(&env, &["--locked"], &["`glib` is recorded with source", "?tag=v1`", "--locked forbids resolving it"]);
    assert_eq!(env.lock(), before, "--locked must not write");
    // without --locked it re-resolves and rewrites
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(env.lock().contains("?tag=v1b#"), "{}", env.lock());
}

#[test]
fn locked_needs_a_lock_that_pins_the_git_dependency() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    rejects(&env, &["--locked"], &["`glib`", "is not recorded", "--locked"]);
    assert!(!env.app().join("mountain.lock").exists());
    assert_eq!(out_of(&env, &[]), "1\n");
    let o = env.mtnc("check", &["--locked"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = env.mtnc("build", &["--locked"]);
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn the_lock_is_byte_identical_across_runs_and_caches() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert!(env.mtnc("check", &[]).status.success());
    let first = env.lock();
    assert!(env.mtnc("check", &[]).status.success());
    assert_eq!(env.lock(), first);
    // a fresh cache and no lock: the same commit, the same bytes
    fs::remove_dir_all(env.home()).unwrap();
    fs::remove_file(env.app().join("mountain.lock")).unwrap();
    assert!(env.mtnc("check", &[]).status.success());
    assert_eq!(env.lock(), first);
}

// ====================================================================================== the cache

#[test]
fn a_pinned_build_works_offline_after_the_origin_is_deleted() {
    let env = Env::new();
    commit_glib(&env, 5, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "5\n");
    fs::remove_dir_all(env.repo("glib")).unwrap();
    assert_eq!(out_of(&env, &["--locked"]), "5\n");
    // and without --locked (the lock still pins it)
    assert_eq!(out_of(&env, &[]), "5\n");
}

#[test]
fn a_damaged_cache_entry_is_rebuilt() {
    let env = Env::new();
    let c = commit_glib(&env, 3, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "3\n");
    let dir = checkout_dir(&env, &c);
    // 1. missing marker
    fs::remove_file(dir.join(".mountain-commit")).unwrap();
    assert_eq!(out_of(&env, &[]), "3\n");
    assert!(dir.join(".mountain-commit").is_file());
    // 2. a marker that names another commit
    fs::write(dir.join(".mountain-commit"), "0000000000000000000000000000000000000000\n").unwrap();
    assert_eq!(out_of(&env, &[]), "3\n");
    assert_eq!(fs::read_to_string(dir.join(".mountain-commit")).unwrap().trim(), c);
    // 3. a half written checkout (no manifest)
    fs::remove_file(dir.join("mountain.toml")).unwrap();
    assert_eq!(out_of(&env, &[]), "3\n");
    assert!(dir.join("mountain.toml").is_file());
}

#[test]
fn a_damaged_cache_entry_without_an_origin_is_a_clear_error() {
    let env = Env::new();
    let c = commit_glib(&env, 3, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "3\n");
    fs::remove_file(checkout_dir(&env, &c).join(".mountain-commit")).unwrap();
    fs::remove_dir_all(env.repo("glib")).unwrap();
    rejects(&env, &[], &["the git dependency `glib`", "cannot be fetched"]);
}

fn checkout_dir(env: &Env, commit: &str) -> PathBuf {
    let base = env.home().join("git").join("checkouts");
    let url_dir = fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
    url_dir.join(commit)
}

#[test]
fn concurrent_builds_of_the_same_dependency_do_not_corrupt_the_cache() {
    let env = Env::new();
    let c = commit_glib(&env, 9, "1.0.0");
    let url = env.url("glib");
    for n in 0..6 {
        env.put(&format!("apps/a{}/mountain.toml", n), &lib_manifest(&format!("app{}", n), "0.1.0", &format!("glib = {{ git = \"{}\" }}", url)));
        env.put(&format!("apps/a{}/main.mtn", n), "import glib;\nfn main() { println(glib::v()); }\n");
    }
    let home = env.home();
    let handles: Vec<_> = (0..6)
        .map(|n| {
            let dir = env.root().join(format!("apps/a{}", n));
            let home = home.clone();
            std::thread::spawn(move || {
                Command::new(env!("CARGO_BIN_EXE_mtnc")).arg("run").arg(&dir).env("MTN_HOME", &home).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap()
            })
        })
        .collect();
    for h in handles {
        let o = h.join().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(String::from_utf8_lossy(&o.stdout), "9\n");
    }
    let dir = checkout_dir(&env, &c);
    assert_eq!(fs::read_to_string(dir.join(".mountain-commit")).unwrap().trim(), c);
    assert!(dir.join("lib.mtn").is_file());
    // no work directories are left behind
    let tmp = env.home().join("git").join("tmp");
    let left = fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "work directories left in the cache");
}

#[test]
fn hooks_of_the_repository_are_never_run() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    let hook = env.repo("glib").join(".git/hooks/post-checkout");
    let witness = env.root().join("hook-ran");
    fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", witness.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(!witness.exists());
}

// ====================================================================================== what the repository must contain

#[test]
fn a_repository_without_a_manifest_is_an_error() {
    let env = Env::new();
    commit(&env, "glib", &[("lib.mtn", "pub fn v() -> i32 { return 1; }\n")], "no manifest");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    rejects(&env, &[], &["the git dependency `glib`", "has no mountain.toml at the root of the repository", "app/mountain.toml:"]);
}

#[test]
fn a_binary_package_in_the_repository_is_an_error() {
    let env = Env::new();
    commit(&env, "glib", &[("mountain.toml", &lib_manifest("glib", "1.0.0", "")), ("main.mtn", "fn main() {}\n")], "binary");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    rejects(&env, &[], &["the dependency `glib` is a binary package", "only a library (lib.mtn) can be imported"]);
}

#[test]
fn the_package_name_must_match_the_dependency_key() {
    let env = Env::new();
    commit(&env, "glib", &[("mountain.toml", &lib_manifest("other", "1.0.0", "")), ("lib.mtn", "pub fn v() -> i32 { return 1; }\n")], "x");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    rejects(&env, &[], &["the dependency is named `glib` but the package in", "is named `other`"]);
}

#[test]
fn a_version_requirement_is_checked_against_the_fetched_package() {
    let env = Env::new();
    commit_glib(&env, 1, "1.2.0");
    let url = env.url("glib");
    app_with(&env, &format!("glib = {{ git = \"{}\", version = \"1.0.0\" }}", url));
    assert_eq!(out_of(&env, &[]), "1\n");
    app_with(&env, &format!("glib = {{ git = \"{}\", version = \"2.0.0\" }}", url));
    rejects(&env, &[], &["requires version `>=2.0.0, <3.0.0`", "has version 1.2.0", "git "]);
}

// ====================================================================================== errors

#[test]
fn unknown_selectors_and_unreachable_urls_are_clear_errors() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    let url = env.url("glib");
    app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"nope\" }}", url));
    rejects(&env, &[], &["the git dependency `glib`", "has no tag `nope`"]);
    app_with(&env, &format!("glib = {{ git = \"{}\", branch = \"nope\" }}", url));
    rejects(&env, &[], &["has no branch `nope`"]);
    app_with(&env, &format!("glib = {{ git = \"{}\", rev = \"0123456789abcdef0123456789abcdef01234567\" }}", url));
    rejects(&env, &[], &["the git dependency `glib`", "cannot be fetched"]);
    app_with(&env, &format!("glib = {{ git = \"{}\", rev = \"abcdef1\" }}", url));
    rejects(&env, &[], &["has no commit `abcdef1`"]);
    app_with(&env, &format!("glib = {{ git = \"{}/does-not-exist\" }}", env.root().display()));
    rejects(&env, &[], &["the git dependency `glib`", "cannot be fetched", "git"]);
}

#[test]
fn a_url_starting_with_a_dash_is_refused() {
    let env = Env::new();
    app_with(&env, "glib = { git = \"--upload-pack=touch pwned\" }");
    rejects(&env, &[], &["the git URL", "may not start with `-`"]);
    assert!(!env.root().join("pwned").exists());
}

#[test]
fn a_missing_git_program_is_a_clear_error() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    let empty = env.root().join("empty-path");
    fs::create_dir_all(&empty).unwrap();
    for cmd in ["check", "build"] {
        let o = Command::new(env!("CARGO_BIN_EXE_mtnc")).arg(cmd).arg(env.app()).env("MTN_HOME", env.home()).env("PATH", &empty).output().unwrap();
        let all = text(&o);
        assert!(!o.status.success(), "{}", all);
        assert!(all.contains("the git dependency `glib`") && all.contains("the `git` program was not found"), "{}", all);
    }
}

#[test]
fn without_mtn_home_and_home_the_error_says_to_set_mtn_home() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    let o = Command::new(env!("CARGO_BIN_EXE_mtnc")).arg("check").arg(env.app()).env_remove("MTN_HOME").env_remove("HOME").output().unwrap();
    let all = text(&o);
    assert!(!o.status.success(), "{}", all);
    assert!(all.contains("set MTN_HOME"), "{}", all);
}

#[test]
fn errors_inside_a_git_dependency_name_the_package_and_the_commit_but_not_the_cache() {
    let env = Env::new();
    let c = commit(&env, "glib", &[("mountain.toml", &lib_manifest("glib", "1.0.0", "")), ("lib.mtn", "pub fn v() -> i32 { return 1; }\n"), ("net/client.mtn", "pub fn bad() -> i32 { return true; }\n")], "bad");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    let t = rejects(&env, &[], &[&format!("package `glib` (git {} @ {}) net/client.mtn", env.url("glib"), &c[..8]), "module net::client"]);
    assert!(!t.contains("checkouts"), "{}", t);
}

// ====================================================================================== graphs

#[test]
fn a_git_dependency_can_depend_on_another_git_dependency() {
    let env = Env::new();
    let cb = commit(&env, "base", &[("mountain.toml", &lib_manifest("base", "1.0.0", "")), ("lib.mtn", "pub fn seed() -> i32 { return 40; }\n")], "base");
    let url_b = env.url("base");
    let ca = commit(
        &env,
        "mid",
        &[("mountain.toml", &lib_manifest("mid", "1.0.0", &format!("base = {{ git = \"{}\" }}", url_b))), ("lib.mtn", "import base;\npub fn v() -> i32 { return base::seed() + 2; }\n")],
        "mid",
    );
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", &format!("mid = {{ git = \"{}\" }}", env.url("mid"))));
    env.put("app/main.mtn", "import mid;\nfn main() { println(mid::v()); }\n");
    assert_eq!(out_of(&env, &[]), "42\n");
    let lock = env.lock();
    assert!(lock.contains(&format!("git+{}#{}", url_b, cb)), "{}", lock);
    assert!(lock.contains(&format!("git+{}#{}", env.url("mid"), ca)), "{}", lock);
    // both are pinned: offline and --locked
    fs::remove_dir_all(env.repo("base")).unwrap();
    fs::remove_dir_all(env.repo("mid")).unwrap();
    assert_eq!(out_of(&env, &["--locked"]), "42\n");
}

#[test]
fn a_git_package_with_a_path_dependency_inside_its_repository() {
    let env = Env::new();
    let c = commit(
        &env,
        "mono",
        &[
            ("mountain.toml", &lib_manifest("mono", "1.0.0", "inner = { path = \"crates/inner\" }")),
            ("lib.mtn", "import inner;\npub fn v() -> i32 { return inner::n() * 2; }\n"),
            ("crates/inner/mountain.toml", &lib_manifest("inner", "0.3.0", "")),
            ("crates/inner/lib.mtn", "pub fn n() -> i32 { return 21; }\n"),
        ],
        "mono",
    );
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", &format!("mono = {{ git = \"{}\" }}", env.url("mono"))));
    env.put("app/main.mtn", "import mono;\nfn main() { println(mono::v()); }\n");
    assert_eq!(out_of(&env, &[]), "42\n");
    let lock = env.lock();
    assert!(lock.contains("name = \"inner\"") && lock.contains(&format!("#{}|path+crates/inner", c)), "{}", lock);
    assert_eq!(out_of(&env, &["--locked"]), "42\n");
}

#[test]
fn a_path_dependency_escaping_the_checkout_is_refused() {
    let env = Env::new();
    commit(
        &env,
        "mono",
        &[("mountain.toml", &lib_manifest("mono", "1.0.0", "outside = { path = \"../outside\" }")), ("lib.mtn", "pub fn v() -> i32 { return 1; }\n")],
        "mono",
    );
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", &format!("mono = {{ git = \"{}\" }}", env.url("mono"))));
    env.put("app/main.mtn", "import mono;\nfn main() {}\n");
    rejects(&env, &[], &["the dependency `outside`", "outside the git repository of package `mono`", "must stay inside its repository"]);
}

#[test]
fn a_diamond_through_two_packages_with_the_same_url_and_commit_is_one_package() {
    let env = Env::new();
    commit_glib(&env, 4, "1.0.0");
    let url = env.url("glib");
    for n in ["a", "b"] {
        env.put(&format!("{}/mountain.toml", n), &lib_manifest(n, "1.0.0", &format!("glib = {{ git = \"{}\" }}", url)));
        env.put(&format!("{}/lib.mtn", n), &format!("import glib;\npub fn {}() -> i32 {{ return glib::v(); }}\n", n));
    }
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", "a = { path = \"../a\" }\nb = { path = \"../b\" }"));
    env.put("app/main.mtn", "import a;\nimport b;\nfn main() { println(a::a() + b::b()); }\n");
    assert_eq!(out_of(&env, &[]), "8\n");
    let lock = env.lock();
    assert_eq!(lock.matches("name = \"glib\"").count(), 1, "{}", lock);
}

#[test]
fn the_same_url_at_different_commits_is_the_two_places_error() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    git(&env.repo("glib"), &["tag", "v1"]);
    commit_glib(&env, 2, "1.0.0");
    git(&env.repo("glib"), &["tag", "v2"]);
    let url = env.url("glib");
    for (n, tag) in [("a", "v1"), ("b", "v2")] {
        env.put(&format!("{}/mountain.toml", n), &lib_manifest(n, "1.0.0", &format!("glib = {{ git = \"{}\", tag = \"{}\" }}", url, tag)));
        env.put(&format!("{}/lib.mtn", n), "pub fn f() -> i32 { return 1; }\n");
    }
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", "a = { path = \"../a\" }\nb = { path = \"../b\" }"));
    env.put("app/main.mtn", "fn main() {}\n");
    rejects(&env, &[], &["the package `glib` is required from two different places", "`a` requires `glib`", "tag = \"v1\"", "`b` requires `glib`", "tag = \"v2\""]);
}

#[test]
fn the_same_name_from_a_git_and_a_path_location_is_the_two_places_error() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    env.put("pglib/mountain.toml", &lib_manifest("glib", "1.0.0", ""));
    env.put("pglib/lib.mtn", "pub fn v() -> i32 { return 1; }\n");
    env.put("a/mountain.toml", &lib_manifest("a", "1.0.0", &format!("glib = {{ git = \"{}\" }}", env.url("glib"))));
    env.put("a/lib.mtn", "pub fn f() -> i32 { return 1; }\n");
    env.put("app/mountain.toml", &lib_manifest("app", "0.1.0", "a = { path = \"../a\" }\nglib = { path = \"../pglib\" }"));
    env.put("app/main.mtn", "fn main() {}\n");
    rejects(&env, &[], &["the package `glib` is required from two different places", "git = ", "path = \"../pglib\""]);
}

#[test]
fn switching_tags_changes_the_program_and_the_lock() {
    let env = Env::new();
    for (n, v) in [(1, "1.0.0"), (2, "1.1.0"), (3, "2.0.0")] {
        commit_glib(&env, n, v);
        git(&env.repo("glib"), &["tag", &format!("v{}", n)]);
    }
    let url = env.url("glib");
    for (tag, want) in [("v1", "1\n"), ("v3", "3\n"), ("v2", "2\n"), ("v1", "1\n")] {
        app_with(&env, &format!("glib = {{ git = \"{}\", tag = \"{}\" }}", url, tag));
        assert_eq!(out_of(&env, &[]), want, "tag {}", tag);
    }
    // a deleted tag: the lock still pins its commit; a fresh resolution (no lock) fails clearly
    git(&env.repo("glib"), &["tag", "-d", "v1"]);
    assert_eq!(out_of(&env, &[]), "1\n");
    fs::remove_file(env.app().join("mountain.lock")).unwrap();
    rejects(&env, &[], &["has no tag `v1`"]);
}

#[test]
fn a_registry_form_requirement_keeps_its_gate_and_the_git_gate_is_gone() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, "glib = \"1.0.0\"");
    rejects(&env, &[], &["no registry exists yet"]);
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    let o = env.mtnc("check", &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!text(&o).contains("milestone M5"));
}

#[test]
fn work_directories_left_by_an_interrupted_build_are_swept_when_an_hour_old() {
    let env = Env::new();
    commit_glib(&env, 1, "1.0.0");
    app_with(&env, &format!("glib = {{ git = \"{}\" }}", env.url("glib")));
    let tmp = env.home().join("git").join("tmp");
    let old = tmp.join("1-0-0");
    let young = tmp.join("2-0-0");
    fs::create_dir_all(old.join("clone")).unwrap();
    fs::create_dir_all(young.join("clone")).unwrap();
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    fs::File::open(&old).unwrap().set_modified(two_hours_ago).unwrap();
    assert_eq!(out_of(&env, &[]), "1\n");
    assert!(!old.exists(), "a work directory older than an hour must be removed");
    assert!(young.exists(), "a young work directory may belong to a running build");
}
