//! The dependency graph and the lockfile (Document 15 §8.6, §8.9; Phase 14 M4).
//!
//! `load_project(root)` loads the package in `root` and, recursively, every package it depends on through
//! `[dependencies]` with a `path`. The result is a `Project`: package 0 is the package being built, the others
//! follow sorted by name, so everything downstream is deterministic. Every problem is reported with the
//! manifest (file and line) it comes from.
//!
//! `git` dependencies are built in milestone M5 and the registry form does not exist yet; both give an error
//! that says so.
//!
//! Lockfile (§8.9, `lock-version = 1`): one `[[package]]` table per package of the graph (the package being built
//! included), sorted by name, with `name`, `version` and `source` (`root`, or `path+<path relative to the root
//! package>`). The text is a pure function of the graph, so it is byte-identical across runs and machines.

use crate::package::{self, DepSource, Package, PackageKind};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// One package of the graph.
#[derive(Debug, Clone)]
pub struct ProjectPackage {
    pub pkg: Package,
    /// where the package is, relative to the root package, with `/` (`.` for the root package, `../lib`)
    pub rel: String,
    /// `[dependencies]`: the identifier an `import` uses -> index in `Project::packages`
    pub deps: BTreeMap<String, usize>,
    canon: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Project {
    /// 0 = the package being built; the others sorted by name
    pub packages: Vec<ProjectPackage>,
}

/// `a/./b/../c` -> `a/c` (purely textual, never touches the file system, so it gives the same answer everywhere).
pub fn normalize(p: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(c),
            },
            other => out.push(other),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.iter().collect()
}

fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        normalize(p)
    } else {
        normalize(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(p))
    }
}

/// `target` expressed relative to `base` (both absolute and normalised), with `/`.
fn relative_to(base: &Path, target: &Path) -> String {
    let b: Vec<Component> = base.components().collect();
    let t: Vec<Component> = target.components().collect();
    let mut i = 0;
    while i < b.len() && i < t.len() && b[i] == t[i] {
        i += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in i..b.len() {
        parts.push("..".to_string());
    }
    for c in &t[i..] {
        parts.push(c.as_os_str().to_string_lossy().to_string());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

struct Loader {
    /// discovery order; index 0 is the root
    pkgs: Vec<ProjectPackage>,
    /// path (as opened) of each package, for error messages that name its manifest
    shown: Vec<PathBuf>,
    root_abs: PathBuf,
    errors: Vec<String>,
    /// package indices currently being visited (for the cycle message)
    stack: Vec<usize>,
    /// package name -> (index, first edge that reached it)
    by_name: BTreeMap<String, (usize, String)>,
}

impl Loader {
    fn manifest_of(&self, i: usize) -> String {
        format!("{}/mountain.toml", self.shown[i].display())
    }

    fn visit(&mut self, i: usize) {
        self.stack.push(i);
        let deps = self.pkgs[i].pkg.manifest.dependencies.clone();
        let owner_name = self.pkgs[i].pkg.manifest.name.clone();
        let manifest = self.manifest_of(i);
        let tops: Vec<String> = self.pkgs[i].pkg.modules.iter().filter(|m| m.path.len() == 1).map(|m| m.path[0].clone()).collect();
        for d in deps {
            let at = format!("{}:{}", manifest, d.line);
            if let Some(why) = package::reserved_reason(&d.ident) {
                self.errors.push(format!("{}: the dependency `{}` cannot be imported: its identifier `{}` is not allowed: {}; rename the package (Document 15 §8.4)", at, d.name, d.ident, why));
                continue;
            }
            if tops.contains(&d.ident) {
                self.errors.push(format!("{}: the dependency `{}` clashes with the module `{}` of package `{}`: a package identifier and a top-level module share one namespace; rename the module (a file or directory `{}`) or the package (Document 15 §8.6)", at, d.name, d.ident, owner_name, d.ident));
                continue;
            }
            let (path, req) = match &d.source {
                DepSource::Registry { .. } => {
                    self.errors.push(format!("{}: the dependency `{}` is written as a plain version requirement, but no registry exists yet; use `{} = {{ path = \"../dir\" }}` or `git` (Document 15 §8.7)", at, d.name, d.name));
                    continue;
                }
                DepSource::Git { .. } => {
                    self.errors.push(format!("{}: the dependency `{}` uses `git`, which is not yet supported by codegen — Phase 14 (git dependencies are built in milestone M5); use `path` for now", at, d.name));
                    continue;
                }
                DepSource::Path { path, req } => (path.clone(), req.clone()),
            };
            let dir = normalize(&self.shown[i].join(&path));
            let abs = absolute(&dir);
            if !dir.is_dir() {
                self.errors.push(format!("{}: the dependency `{}` points to `{}`, which is not an existing directory", at, d.name, path));
                continue;
            }
            if !dir.join("mountain.toml").is_file() {
                self.errors.push(format!("{}: the dependency `{}` points to `{}`, which has no mountain.toml (a dependency is a package: a directory with a mountain.toml and a lib.mtn)", at, d.name, path));
                continue;
            }
            let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| abs.clone());
            let edge = format!("`{}` requires `{}` = {{ path = \"{}\" }} ({})", owner_name, d.name, path, at);
            // the package it points to is already known (diamond, cycle, itself)
            if let Some(j) = self.pkgs.iter().position(|p| p.canon == canon) {
                if j == i {
                    self.errors.push(format!("{}: the package `{}` lists itself as the dependency `{}`; a package cannot depend on itself", at, owner_name, d.name));
                    continue;
                }
                if self.pkgs[j].pkg.manifest.name != d.name {
                    self.errors.push(format!("{}: the dependency is named `{}` but the package in `{}` is named `{}`; the name in `[dependencies]` must be the package's own name (Document 15 §8.6)", at, d.name, path, self.pkgs[j].pkg.manifest.name));
                    continue;
                }
                if self.stack.contains(&j) {
                    let from = self.stack.iter().position(|&x| x == j).unwrap_or(0);
                    let mut names: Vec<String> = self.stack[from..].iter().map(|&x| self.pkgs[x].pkg.manifest.name.clone()).collect();
                    names.push(self.pkgs[j].pkg.manifest.name.clone());
                    self.errors.push(format!("{}: dependency cycle: {} (a package cannot depend on itself, directly or through others; Document 15 §8.9)", at, names.join(" -> ")));
                    continue;
                }
                self.check_version(&d.name, &req, j, &at);
                self.pkgs[i].deps.insert(d.ident.clone(), j);
                continue;
            }
            let loaded = match package::load_package(&dir) {
                Ok(p) => p,
                Err(es) => {
                    self.errors.extend(es.into_iter().map(|e| if e.starts_with("error:") { e } else { format!("error: {}", e) }));
                    continue;
                }
            };
            if loaded.manifest.name != d.name {
                self.errors.push(format!("{}: the dependency is named `{}` but the package in `{}` is named `{}`; the name in `[dependencies]` must be the package's own name (Document 15 §8.6)", at, d.name, path, loaded.manifest.name));
                continue;
            }
            if loaded.kind == PackageKind::Binary {
                self.errors.push(format!("{}: the dependency `{}` is a binary package (it has main.mtn); only a library (lib.mtn) can be imported (Document 15 §8.6)", at, d.name));
                continue;
            }
            if let Some((k, first)) = self.by_name.get(&d.name).cloned() {
                if self.pkgs[k].canon != canon {
                    self.errors.push(format!("the package `{}` is required from two different places (one version of one package per build; Document 15 §8.9): {} and {}", d.name, first, edge));
                    continue;
                }
            }
            if loaded.manifest.name == self.pkgs[0].pkg.manifest.name {
                self.errors.push(format!("{}: the dependency `{}` has the same name as the package being built; package names must be unique in a build", at, d.name));
                continue;
            }
            let j = self.pkgs.len();
            let rel = relative_to(&self.root_abs, &abs);
            self.pkgs.push(ProjectPackage { pkg: loaded, rel, deps: BTreeMap::new(), canon });
            self.shown.push(dir);
            self.by_name.insert(d.name.clone(), (j, edge));
            self.check_version(&d.name, &req, j, &at);
            self.pkgs[i].deps.insert(d.ident.clone(), j);
            self.visit(j);
        }
        self.stack.pop();
    }

    fn check_version(&mut self, name: &str, req: &Option<crate::semver::VersionReq>, j: usize, at: &str) {
        if let Some(r) = req {
            let v = &self.pkgs[j].pkg.manifest.version;
            if !r.matches(v) {
                self.errors.push(format!("{}: the dependency `{}` requires version `{}` but the package in `{}` has version {}; change the requirement or the dependency's version", at, name, r, self.pkgs[j].rel, v));
            }
        }
    }
}

/// Loads the package in `root` and its dependency graph. All problems found are returned together.
pub fn load_project(root: &Path) -> Result<Project, Vec<String>> {
    let pkg = package::load_package(root)?;
    let root_abs = absolute(root);
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root_abs.clone());
    let mut l = Loader { pkgs: Vec::new(), shown: Vec::new(), root_abs, errors: Vec::new(), stack: Vec::new(), by_name: BTreeMap::new() };
    l.by_name.insert(pkg.manifest.name.clone(), (0, "the package being built".to_string()));
    l.pkgs.push(ProjectPackage { pkg, rel: ".".to_string(), deps: BTreeMap::new(), canon });
    l.shown.push(root.to_path_buf());
    l.visit(0);
    if !l.errors.is_empty() {
        let mut e = l.errors;
        e.dedup();
        return Err(e);
    }
    // sorted by name (the root stays first), so the order never depends on the discovery order
    let n = l.pkgs.len();
    let mut order: Vec<usize> = (1..n).collect();
    order.sort_by(|&a, &b| l.pkgs[a].pkg.manifest.name.cmp(&l.pkgs[b].pkg.manifest.name));
    let mut new_index = vec![0usize; n];
    for (pos, &old) in order.iter().enumerate() {
        new_index[old] = pos + 1;
    }
    let mut slots: Vec<Option<ProjectPackage>> = l.pkgs.into_iter().map(Some).collect();
    let mut packages: Vec<ProjectPackage> = Vec::with_capacity(n);
    packages.push(slots[0].take().unwrap());
    for &old in &order {
        packages.push(slots[old].take().unwrap());
    }
    for p in packages.iter_mut() {
        for v in p.deps.values_mut() {
            *v = new_index[*v];
        }
    }
    Ok(Project { packages })
}

// ------------------------------------------------------------------------------------------------ lockfile

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LockEntry {
    pub name: String,
    pub version: String,
    pub source: String,
}

impl Project {
    /// What `mountain.lock` must say for this graph.
    pub fn lock_entries(&self) -> Vec<LockEntry> {
        let mut v: Vec<LockEntry> = self
            .packages
            .iter()
            .enumerate()
            .map(|(i, p)| LockEntry {
                name: p.pkg.manifest.name.clone(),
                version: p.pkg.manifest.version.to_string(),
                source: if i == 0 { "root".to_string() } else { format!("path+{}", p.rel) },
            })
            .collect();
        v.sort();
        v
    }

    pub fn lock_text(&self) -> String {
        let mut s = String::from("# generated by mtnc; do not edit by hand\nlock-version = 1\n");
        for e in self.lock_entries() {
            s.push_str(&format!("\n[[package]]\nname = \"{}\"\nversion = \"{}\"\nsource = \"{}\"\n", e.name, e.version, e.source));
        }
        s
    }
}

/// Reads the entries of a lock file. Errors name the line.
pub fn parse_lock(text: &str) -> Result<Vec<LockEntry>, String> {
    let mut entries: Vec<LockEntry> = Vec::new();
    let mut cur: Option<(String, String, String)> = None;
    let mut saw_version = false;
    let flush = |cur: &mut Option<(String, String, String)>, entries: &mut Vec<LockEntry>, line: usize| -> Result<(), String> {
        if let Some((n, v, s)) = cur.take() {
            if n.is_empty() || v.is_empty() || s.is_empty() {
                return Err(format!("line {}: a [[package]] table needs `name`, `version` and `source`", line));
            }
            entries.push(LockEntry { name: n, version: v, source: s });
        }
        Ok(())
    };
    for (idx, raw) in text.lines().enumerate() {
        let line = idx + 1;
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t == "[[package]]" {
            flush(&mut cur, &mut entries, line)?;
            cur = Some((String::new(), String::new(), String::new()));
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            return Err(format!("line {}: expected `key = value`", line));
        };
        let (k, v) = (k.trim(), v.trim());
        if k == "lock-version" && cur.is_none() {
            if v != "1" {
                return Err(format!("line {}: unsupported lock-version {} (this mtnc reads lock-version = 1)", line, v));
            }
            saw_version = true;
            continue;
        }
        let Some(val) = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')) else {
            return Err(format!("line {}: the value of `{}` must be a string", line, k));
        };
        match (&mut cur, k) {
            (Some(c), "name") => c.0 = val.to_string(),
            (Some(c), "version") => c.1 = val.to_string(),
            (Some(c), "source") => c.2 = val.to_string(),
            _ => return Err(format!("line {}: unexpected key `{}`", line, k)),
        }
    }
    flush(&mut cur, &mut entries, text.lines().count())?;
    if !saw_version {
        return Err("the `lock-version = 1` line is missing".to_string());
    }
    Ok(entries)
}

/// What is different between the recorded lock and the one the graph needs (empty = current).
pub fn lock_differences(recorded: &[LockEntry], wanted: &[LockEntry]) -> Vec<String> {
    let mut out = Vec::new();
    let rec: BTreeMap<&str, &LockEntry> = recorded.iter().map(|e| (e.name.as_str(), e)).collect();
    let want: BTreeMap<&str, &LockEntry> = wanted.iter().map(|e| (e.name.as_str(), e)).collect();
    for (n, w) in &want {
        match rec.get(n) {
            None => out.push(format!("`{}` {} ({}) is not recorded", w.name, w.version, w.source)),
            Some(r) => {
                if r.version != w.version {
                    out.push(format!("`{}` is recorded as version {} but its manifest now says {}", w.name, r.version, w.version));
                } else if r.source != w.source {
                    out.push(format!("`{}` is recorded with source `{}` but it is now `{}`", w.name, r.source, w.source));
                }
            }
        }
    }
    for (n, r) in &rec {
        if !want.contains_key(n) {
            out.push(format!("`{}` {} is recorded but no longer used", r.name, r.version));
        }
    }
    out
}

/// Checks (and, unless `locked`, updates) `<root>/mountain.lock` for the project. A package without
/// dependencies has nothing to lock and gets no lock file. Returns the errors to print.
pub fn sync_lock(project: &Project, root: &Path, locked: bool) -> Result<(), Vec<String>> {
    if project.packages.len() == 1 {
        return Ok(());
    }
    let path = root.join("mountain.lock");
    let shown = path.display().to_string();
    let wanted_text = project.lock_text();
    let existing = std::fs::read(&path).ok();
    if let Some(bytes) = &existing {
        if bytes == wanted_text.as_bytes() {
            return Ok(());
        }
    }
    // different from what is needed
    let reasons: Vec<String> = match &existing {
        None => vec!["the file does not exist".to_string()],
        Some(bytes) => match std::str::from_utf8(bytes).map_err(|e| e.to_string()).and_then(|t| parse_lock(t)) {
            Err(e) => vec![format!("it is not a valid lock file ({})", e)],
            Ok(rec) => {
                let d = lock_differences(&rec, &project.lock_entries());
                if d.is_empty() {
                    vec!["its text differs from the generated one (formatting)".to_string()]
                } else {
                    d
                }
            }
        },
    };
    if locked {
        return Err(vec![format!(
            "error: {} is out of date and --locked forbids changing it: {}; run `mtnc build` or `mtnc check` once without --locked and commit the new mountain.lock (Document 15 §8.9)",
            shown,
            reasons.join("; ")
        )]);
    }
    std::fs::write(&path, wanted_text).map_err(|e| vec![format!("error: could not write {}: {}", shown, e)])?;
    Ok(())
}
