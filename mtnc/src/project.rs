//! The dependency graph and the lockfile (Document 15 §8.6, §8.9; Phase 14 M4).
//!
//! `load_project(root)` loads the package in `root` and, recursively, every package it depends on through
//! `[dependencies]` with a `path`. The result is a `Project`: package 0 is the package being built, the others
//! follow sorted by name, so everything downstream is deterministic. Every problem is reported with the
//! manifest (file and line) it comes from.
//!
//! `git` dependencies are fetched by `crate::git`; the registry form does not exist yet and gives an error that
//! says so.
//!
//! Lockfile (§8.9, `lock-version = 1`): one `[[package]]` table per package of the graph (the package being built
//! included), sorted by name, with `name`, `version` and `source` (`root`, or `path+<path relative to the root
//! package>`). The text is a pure function of the graph, so it is byte-identical across runs and machines.

use crate::git;
use crate::package::{self, DepSource, GitRef, Package, PackageKind};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// One package of the graph.
#[derive(Debug, Clone)]
pub struct ProjectPackage {
    pub pkg: Package,
    /// where the package is, relative to the root package, with `/` (`.` for the root package, `../lib`); for a
    /// git package the text `git <url> @ <first 8 hex of the commit>`. Used in messages; never a cache path.
    pub rel: String,
    /// the `source` of the package's `[[package]]` entry in `mountain.lock`
    pub source: String,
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
    /// path (as opened) of each package; for a git package the cache checkout (never shown to the user)
    shown: Vec<PathBuf>,
    /// the checkout directory a package lives in (git packages and the path dependencies inside them): such
    /// packages may not reach outside of it
    jail: Vec<Option<PathBuf>>,
    /// for the same packages: (label, lock source) of the git repository they live in
    jbase: Vec<Option<(String, String)>>,
    root_abs: PathBuf,
    errors: Vec<String>,
    /// package indices currently being visited (for the cycle message)
    stack: Vec<usize>,
    /// package name -> (index, first edge that reached it)
    by_name: BTreeMap<String, (usize, String)>,
    /// entries of the lock file read before resolving (pins git dependencies)
    lock: Vec<LockEntry>,
    locked: bool,
    /// (url, selector) -> checkout, so a diamond resolves a git dependency once
    memo: BTreeMap<(String, String), git::Checkout>,
}

/// Where a dependency was found.
struct Located {
    dir: PathBuf,
    canon: PathBuf,
    /// `../lib` or `git <url> @ 1234abcd`
    label: String,
    source: String,
    jail: Option<PathBuf>,
    base: Option<(String, String)>,
    /// how the edge is written in the manifest (for "two places" errors)
    edge_text: String,
    req: Option<crate::semver::VersionReq>,
}

fn selector_text(r: &GitRef) -> String {
    match r {
        GitRef::Default => String::new(),
        GitRef::Rev(x) => format!("?rev={}", x),
        GitRef::Tag(x) => format!("?tag={}", x),
        GitRef::Branch(x) => format!("?branch={}", x),
    }
}

fn selector_written(r: &GitRef) -> String {
    match r {
        GitRef::Default => String::new(),
        GitRef::Rev(x) => format!(", rev = \"{}\"", x),
        GitRef::Tag(x) => format!(", tag = \"{}\"", x),
        GitRef::Branch(x) => format!(", branch = \"{}\"", x),
    }
}

/// `git+<url>?<selector>` (without the `#commit`): what the manifest says, as it is kept in the lock.
fn git_source_key(url: &str, r: &GitRef) -> String {
    format!("git+{}{}", url, selector_text(r))
}

/// The commit a lock entry records for `name` if its source was written for exactly this URL and selector.
fn pinned_commit(lock: &[LockEntry], name: &str, key: &str) -> Option<String> {
    let e = lock.iter().find(|e| e.name == name)?;
    let (head, rest) = e.source.rsplit_once('#')?;
    if head != key {
        return None;
    }
    let commit = rest.split('|').next().unwrap_or("");
    if commit.len() == 40 && commit.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)) {
        Some(commit.to_string())
    } else {
        None
    }
}

impl Loader {
    /// How a manifest is named in messages.
    fn manifest_of(&self, i: usize) -> String {
        if i == 0 || !self.pkgs[i].rel.starts_with("git ") {
            format!("{}/mountain.toml", self.shown[i].display())
        } else {
            format!("package `{}` ({}) mountain.toml", self.pkgs[i].pkg.manifest.name, self.pkgs[i].rel)
        }
    }

    /// Finds the directory of a dependency: a path (relative to the manifest, kept inside a git checkout if the
    /// manifest is in one) or a git repository (fetched into the cache). Pushes the error and returns None on failure.
    fn locate(&mut self, i: usize, d: &package::Dependency, at: &str, owner_name: &str) -> Option<Located> {
        match &d.source {
            DepSource::Registry { .. } => {
                self.errors.push(format!("{}: the dependency `{}` is written as a plain version requirement, but no registry exists yet (a package registry is planned after Phase 25); use `{} = {{ path = \"../dir\" }}` or `git` (Document 15 §8.7)", at, d.name, d.name));
                None
            }
            DepSource::Path { path, req } => {
                let dir = normalize(&self.shown[i].join(path));
                let abs = absolute(&dir);
                if let Some(jail) = self.jail[i].clone() {
                    // refuse an escaping path before looking at the disk: it need not exist to be wrong
                    if !dir.starts_with(normalize(&jail)) {
                        self.errors.push(format!("{}: the dependency `{}` points to `{}`, which is outside the git repository of package `{}`; a path dependency of a git package must stay inside its repository", at, d.name, path, owner_name));
                        return None;
                    }
                }
                if !dir.is_dir() {
                    self.errors.push(format!("{}: the dependency `{}` points to `{}`, which is not an existing directory", at, d.name, path));
                    return None;
                }
                if !dir.join("mountain.toml").is_file() {
                    self.errors.push(format!("{}: the dependency `{}` points to `{}`, which has no mountain.toml (a dependency is a package: a directory with a mountain.toml and a lib.mtn)", at, d.name, path));
                    return None;
                }
                let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| abs.clone());
                let edge_text = format!("`{}` requires `{}` = {{ path = \"{}\" }} ({})", owner_name, d.name, path, at);
                if let Some(jail) = self.jail[i].clone() {
                    // a path dependency of a git package stays inside the checkout
                    let jail_canon = std::fs::canonicalize(&jail).unwrap_or(jail.clone());
                    if !canon.starts_with(&jail_canon) {
                        self.errors.push(format!("{}: the dependency `{}` points to `{}`, which is outside the git repository of package `{}`; a path dependency of a git package must stay inside its repository", at, d.name, path, owner_name));
                        return None;
                    }
                    let sub = relative_to(&jail_canon, &canon);
                    let (base_label, base_source) = self.jbase[i].clone().unwrap_or_default();
                    let label = if sub == "." { base_label.clone() } else { format!("{}/{}", base_label, sub) };
                    let source = if sub == "." { base_source.clone() } else { format!("{}|path+{}", base_source, sub) };
                    return Some(Located { dir, canon, label, source, jail: Some(jail), base: Some((base_label, base_source)), edge_text, req: req.clone() });
                }
                let rel = relative_to(&self.root_abs, &abs);
                Some(Located { dir, canon, label: rel.clone(), source: format!("path+{}", rel), jail: None, base: None, edge_text, req: req.clone() })
            }
            DepSource::Git { url, reference, req } => {
                let key = git_source_key(url, reference);
                let edge_text = format!("`{}` requires `{}` = {{ git = \"{}\"{} }} ({})", owner_name, d.name, url, selector_written(reference), at);
                let memo_key = (url.clone(), selector_text(reference));
                let co = if let Some(c) = self.memo.get(&memo_key) {
                    c.clone()
                } else {
                    let pinned = pinned_commit(&self.lock, &d.name, &key);
                    if pinned.is_none() && self.locked {
                        let why = match self.lock.iter().find(|e| e.name == d.name) {
                            Some(e) => format!("`{}` is recorded with source `{}` but the manifest now says `{}`", d.name, e.source.split('#').next().unwrap_or(""), key),
                            None => format!("`{}` ({}) is not recorded", d.name, key),
                        };
                        self.errors.push(format!("{}: mountain.lock cannot pin the git dependency `{}` and --locked forbids resolving it: {}; run `mtnc build` or `mtnc check` once without --locked and commit the new mountain.lock (Document 15 §8.9)", at, d.name, why));
                        return None;
                    }
                    match git::resolve(url, reference, pinned.as_deref()) {
                        Ok(c) => {
                            self.memo.insert(memo_key, c.clone());
                            c
                        }
                        Err(e) => {
                            self.errors.push(format!("{}: the git dependency `{}` ({}) cannot be fetched: {}", at, d.name, url, e));
                            return None;
                        }
                    }
                };
                if !co.dir.join("mountain.toml").is_file() {
                    self.errors.push(format!("{}: the git dependency `{}` ({} @ {}) has no mountain.toml at the root of the repository (a dependency is a package: a repository with a mountain.toml and a lib.mtn at its root)", at, d.name, url, &co.commit[..8]));
                    return None;
                }
                let label = format!("git {} @ {}", url, &co.commit[..8]);
                let source = format!("{}#{}", key, co.commit);
                let canon = std::fs::canonicalize(&co.dir).unwrap_or_else(|_| co.dir.clone());
                let base = Some((label.clone(), source.clone()));
                Some(Located { dir: co.dir.clone(), canon, label, source, jail: Some(co.dir), base, edge_text, req: req.clone() })
            }
        }
    }

    /// Error text mentioning a checkout path: the cache location is never shown.
    fn hide_cache(&self, text: &str, loc: &Located, name: &str) -> String {
        if !loc.source.starts_with("git+") {
            return text.to_string(); // a path dependency lives in the user's tree: its paths are fine to show
        }
        let mut t = text.replace(&loc.dir.display().to_string(), &format!("package `{}` ({})", name, loc.label));
        if let Some(j) = &loc.jail {
            t = t.replace(&j.display().to_string(), &format!("package `{}` ({})", name, loc.label));
        }
        t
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
            let Some(loc) = self.locate(i, &d, &at, &owner_name) else { continue };
            let where_text = loc.label.clone();
            // the package it points to is already known (diamond, cycle, itself)
            if let Some(j) = self.pkgs.iter().position(|p| p.canon == loc.canon) {
                if j == i {
                    self.errors.push(format!("{}: the package `{}` lists itself as the dependency `{}`; a package cannot depend on itself", at, owner_name, d.name));
                    continue;
                }
                if self.pkgs[j].pkg.manifest.name != d.name {
                    self.errors.push(format!("{}: the dependency is named `{}` but the package in `{}` is named `{}`; the name in `[dependencies]` must be the package's own name (Document 15 §8.6)", at, d.name, where_text, self.pkgs[j].pkg.manifest.name));
                    continue;
                }
                if self.stack.contains(&j) {
                    let from = self.stack.iter().position(|&x| x == j).unwrap_or(0);
                    let mut names: Vec<String> = self.stack[from..].iter().map(|&x| self.pkgs[x].pkg.manifest.name.clone()).collect();
                    names.push(self.pkgs[j].pkg.manifest.name.clone());
                    self.errors.push(format!("{}: dependency cycle: {} (a package cannot depend on itself, directly or through others; Document 15 §8.9)", at, names.join(" -> ")));
                    continue;
                }
                self.check_version(&d.name, &loc.req, j, &at);
                self.pkgs[i].deps.insert(d.ident.clone(), j);
                continue;
            }
            let loaded = match package::load_package(&loc.dir) {
                Ok(p) => p,
                Err(es) => {
                    let name = d.name.clone();
                    let msgs: Vec<String> = es.into_iter().map(|e| self.hide_cache(&e, &loc, &name)).collect();
                    self.errors.extend(msgs.into_iter().map(|e| if e.starts_with("error:") { e } else { format!("error: {}", e) }));
                    continue;
                }
            };
            if loaded.manifest.name != d.name {
                self.errors.push(format!("{}: the dependency is named `{}` but the package in `{}` is named `{}`; the name in `[dependencies]` must be the package's own name (Document 15 §8.6)", at, d.name, where_text, loaded.manifest.name));
                continue;
            }
            if loaded.kind == PackageKind::Binary {
                self.errors.push(format!("{}: the dependency `{}` is a binary package (it has main.mtn); only a library (lib.mtn) can be imported (Document 15 §8.6)", at, d.name));
                continue;
            }
            if let Some((k, first)) = self.by_name.get(&d.name).cloned() {
                if self.pkgs[k].canon != loc.canon {
                    self.errors.push(format!("the package `{}` is required from two different places (one version of one package per build; Document 15 §8.9): {} and {}", d.name, first, loc.edge_text));
                    continue;
                }
            }
            if loaded.manifest.name == self.pkgs[0].pkg.manifest.name {
                self.errors.push(format!("{}: the dependency `{}` has the same name as the package being built; package names must be unique in a build", at, d.name));
                continue;
            }
            let j = self.pkgs.len();
            self.pkgs.push(ProjectPackage { pkg: loaded, rel: loc.label.clone(), source: loc.source.clone(), deps: BTreeMap::new(), canon: loc.canon.clone() });
            self.shown.push(loc.dir.clone());
            self.jail.push(loc.jail.clone());
            self.jbase.push(loc.base.clone());
            self.by_name.insert(d.name.clone(), (j, loc.edge_text.clone()));
            self.check_version(&d.name, &loc.req, j, &at);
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

/// Loads the package in `root` and its dependency graph. All problems found are returned together. `locked` is
/// `--locked`: a git dependency that `mountain.lock` does not pin is then an error instead of being resolved.
pub fn load_project(root: &Path, locked: bool) -> Result<Project, Vec<String>> {
    let pkg = package::load_package(root)?;
    let root_abs = absolute(root);
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root_abs.clone());
    // the lock as it is now (an unreadable one is reported later by `sync_lock`; here it pins nothing)
    let lock = std::fs::read_to_string(root.join("mountain.lock")).ok().and_then(|t| parse_lock(&t).ok()).unwrap_or_default();
    let mut l = Loader { pkgs: Vec::new(), shown: Vec::new(), jail: Vec::new(), jbase: Vec::new(), root_abs, errors: Vec::new(), stack: Vec::new(), by_name: BTreeMap::new(), lock, locked, memo: BTreeMap::new() };
    l.by_name.insert(pkg.manifest.name.clone(), (0, "the package being built".to_string()));
    l.pkgs.push(ProjectPackage { pkg, rel: ".".to_string(), source: "root".to_string(), deps: BTreeMap::new(), canon });
    l.shown.push(root.to_path_buf());
    l.jail.push(None);
    l.jbase.push(None);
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
                source: if i == 0 { "root".to_string() } else { p.source.clone() },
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
    std::fs::write(&path, wanted_text).map_err(|e| vec![format!("error: could not write {}: {} (the lock file must be writable; or commit an up-to-date mountain.lock and build with --locked)", shown, e)])?;
    Ok(())
}
