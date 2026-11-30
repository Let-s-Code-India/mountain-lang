//! The package model (Document 15 §8.1, §8.2, §8.7): the validated `mountain.toml` manifest and package
//! discovery (root file, module files, namespace directories). Phase 14 M1; the name-resolution pass (M2)
//! builds on this. Nothing here touches the compiler passes.

use crate::semver::{Version, VersionReq};
use crate::token::Keyword;
use crate::toml::{self, Entry, Spanned, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Names that no module (file, directory, inline `mod`) and no imported package may use (Document 15 §8.4).
/// `std` plus the compiler-known names. PROVISIONAL list for M1: M2 replaces it with the set collected
/// from the compiler's own tables (`PROGRESS.md` lists it).
pub const COMPILER_KNOWN_NAMES: &[&str] = &[
    "std", "print", "println", "eprint", "eprintln", "thread", "Atomic", "Ordering", "channel", "Box", "Rc", "Arc", "Weak",
    "Mutex", "RwLock", "Spinlock", "Option", "Result", "Some", "None", "Ok", "Err", "String", "Vec", "Future", "Generator",
    "JoinHandle", "ActorRef", "Allocator", "Drop", "join", "yieldNow", "sleepMs", "pinToCore", "sizeOf", "alignOf",
    "alloc", "dealloc", "copy", "copyNonOverlapping", "dropInPlace", "panic", "assert", "ensure", "drop", "select",
];

/// Why a word may not be a module or package name, if it may not.
pub fn reserved_reason(name: &str) -> Option<String> {
    if name == "std" {
        return Some("`std` is reserved for the standard library".to_string());
    }
    if COMPILER_KNOWN_NAMES.contains(&name) {
        return Some(format!("`{}` is a compiler-known name", name));
    }
    if let Some(k) = Keyword::from_str(name) {
        if k.forbidden_as_field_name() {
            return Some(format!("`{}` is a keyword", name));
        }
    }
    None
}

// ------------------------------------------------------------------------------------------------ manifest

#[derive(Debug, Clone, PartialEq)]
pub struct ManifestError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl ManifestError {
    pub fn render(&self, file: &str) -> String {
        format!("{}:{}:{}: {}", file, self.line, self.col, self.message)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum GitRef {
    Default,
    Rev(String),
    Tag(String),
    Branch(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum DepSource {
    /// `name = "1.2.0"` (no registry exists yet; resolving it is an error in M4).
    Registry { req: VersionReq },
    Path { path: String, req: Option<VersionReq> },
    Git { url: String, reference: GitRef },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Dependency {
    /// As written in the manifest (may contain `-`).
    pub name: String,
    /// The identifier `import` uses: `-` replaced by `_` (§8.6).
    pub ident: String,
    pub source: DepSource,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: Version,
    pub authors: Vec<String>,
    pub edition: Option<String>,
    /// Sorted by name (deterministic).
    pub dependencies: Vec<Dependency>,
    pub native: bool,
    pub wasm: bool,
}

struct V {
    errors: Vec<ManifestError>,
}

impl V {
    fn at(&mut self, line: usize, col: usize, message: impl Into<String>) {
        self.errors.push(ManifestError { line, col, message: message.into() });
    }
    fn str_of<'a>(&mut self, e: &'a Entry, table: &str) -> Option<&'a str> {
        match &e.value.value {
            Value::Str(s) => Some(s.as_str()),
            other => {
                self.at(e.value.line, e.value.col, format!("`{}` in [{}] must be a string, found {}", e.key, table, other.kind()));
                None
            }
        }
    }
}

fn valid_package_name(n: &str) -> Result<(), String> {
    if n.is_empty() {
        return Err("a package name may not be empty".to_string());
    }
    let first = n.chars().next().unwrap();
    if !first.is_ascii_lowercase() {
        return Err(format!("`{}` is not a valid package name: it must start with a lowercase ASCII letter", n));
    }
    if let Some(bad) = n.chars().find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_')) {
        return Err(format!("`{}` is not a valid package name: `{}` is not allowed; use lowercase ASCII letters, digits, `-` and `_`", n, bad));
    }
    Ok(())
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn git_word_ok(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\' || c == '~' || c == '^' || c == ':' || c == '?' || c == '*' || c == '[')
}

pub fn parse_manifest(text: &str) -> Result<Manifest, Vec<ManifestError>> {
    let doc = toml::parse(text).map_err(|e| vec![ManifestError { line: e.line, col: e.col, message: e.message }])?;
    validate(&doc)
}

pub fn parse_manifest_bytes(bytes: &[u8]) -> Result<Manifest, Vec<ManifestError>> {
    let doc = toml::parse_bytes(bytes).map_err(|e| vec![ManifestError { line: e.line, col: e.col, message: e.message }])?;
    validate(&doc)
}

/// Reads and validates `<dir>/mountain.toml`. Errors are rendered as `path:line:col: message`.
pub fn read_manifest(dir: &Path) -> Result<Manifest, Vec<String>> {
    let path = dir.join("mountain.toml");
    let shown = path.display().to_string();
    let bytes = fs::read(&path).map_err(|e| vec![format!("{}: cannot read the manifest: {}", shown, e)])?;
    parse_manifest_bytes(&bytes).map_err(|es| es.iter().map(|e| e.render(&shown)).collect())
}

fn validate(doc: &toml::Document) -> Result<Manifest, Vec<ManifestError>> {
    let mut v = V { errors: Vec::new() };
    let mut name = None;
    let mut version = None;
    let mut authors = Vec::new();
    let mut edition = None;
    let mut deps: Vec<Dependency> = Vec::new();
    let mut native = true;
    let mut wasm = false;
    let mut have_package = false;

    for t in &doc.tables {
        match t.name.as_str() {
            "" => {
                for e in &t.entries {
                    v.at(e.key_line, e.key_col, format!("the key `{}` is outside any table; put it under [package], [dependencies] or [targets]", e.key));
                }
            }
            "package" => {
                have_package = true;
                for e in &t.entries {
                    match e.key.as_str() {
                        "name" => {
                            if let Some(s) = v.str_of(e, "package") {
                                match valid_package_name(s) {
                                    Err(m) => v.at(e.value.line, e.value.col, m),
                                    Ok(()) => {
                                        let ident = s.replace('-', "_");
                                        if let Some(why) = reserved_reason(&ident) {
                                            v.at(e.value.line, e.value.col, format!("the package name `{}` is not allowed: {}; choose another name", s, why));
                                        } else {
                                            name = Some(s.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        "version" => {
                            if let Some(s) = v.str_of(e, "package") {
                                match Version::parse(s) {
                                    Ok(ver) => version = Some(ver),
                                    Err(m) => v.at(e.value.line, e.value.col, format!("bad `version`: {}", m)),
                                }
                            }
                        }
                        "authors" => match &e.value.value {
                            Value::Array(items) => {
                                for it in items {
                                    match &it.value {
                                        Value::Str(s) => authors.push(s.clone()),
                                        other => v.at(it.line, it.col, format!("`authors` must be an array of strings, found {} inside it", other.kind())),
                                    }
                                }
                            }
                            other => v.at(e.value.line, e.value.col, format!("`authors` in [package] must be an array of strings, found {}", other.kind())),
                        },
                        "edition" => {
                            if let Some(s) = v.str_of(e, "package") {
                                if s == "2026" {
                                    edition = Some(s.to_string());
                                } else {
                                    v.at(e.value.line, e.value.col, format!("unsupported edition \"{}\"; the only edition is \"2026\"", s));
                                }
                            }
                        }
                        other => v.at(e.key_line, e.key_col, format!("unknown key `{}` in [package]; the keys are name, version, authors, edition", other)),
                    }
                }
                if name.is_none() && !t.entries.iter().any(|e| e.key == "name") {
                    v.at(t.line, t.col, "[package] has no `name`; add for example `name = \"my-app\"`");
                }
                if version.is_none() && !t.entries.iter().any(|e| e.key == "version") {
                    v.at(t.line, t.col, "[package] has no `version`; add for example `version = \"0.1.0\"`");
                }
            }
            "dependencies" => {
                for e in &t.entries {
                    if let Some(d) = dependency(&mut v, e) {
                        deps.push(d);
                    }
                }
            }
            "targets" => {
                for e in &t.entries {
                    match e.key.as_str() {
                        "native" | "wasm" => match &e.value.value {
                            Value::Bool(b) => {
                                if e.key == "native" {
                                    native = *b;
                                } else {
                                    wasm = *b;
                                }
                            }
                            other => v.at(e.value.line, e.value.col, format!("`{}` in [targets] must be true or false, found {}", e.key, other.kind())),
                        },
                        other => v.at(e.key_line, e.key_col, format!("unknown key `{}` in [targets]; the keys are native and wasm", other)),
                    }
                }
            }
            other => v.at(t.line, t.col, format!("unknown table [{}]; the tables are [package], [dependencies], [targets]", other)),
        }
    }
    if !have_package {
        v.at(1, 1, "the manifest has no [package] table; start with `[package]`, `name = \"...\"`, `version = \"0.1.0\"`");
    }

    // identifiers must be unique, and a package may not depend on itself
    deps.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, d) in deps.iter().enumerate() {
        if let Some(&first) = seen.get(&d.ident) {
            let a = &deps[first];
            let line = a.line.max(d.line);
            v.at(line, 1, format!("the dependencies `{}` and `{}` would both be imported as `{}`; rename one (`-` and `_` count as the same letter)", a.name, d.name, a.ident));
        } else {
            seen.insert(d.ident.clone(), i);
        }
    }
    if let Some(n) = &name {
        let own = n.replace('-', "_");
        for d in &deps {
            if d.ident == own {
                v.at(d.line, 1, format!("the package `{}` lists itself as a dependency", n));
            }
        }
    }

    if !v.errors.is_empty() {
        v.errors.sort_by(|a, b| (a.line, a.col, &a.message).cmp(&(b.line, b.col, &b.message)));
        v.errors.dedup();
        return Err(v.errors);
    }
    Ok(Manifest { name: name.unwrap(), version: version.unwrap(), authors, edition, dependencies: deps, native, wasm })
}

fn dependency(v: &mut V, e: &Entry) -> Option<Dependency> {
    let mut ok = true;
    if let Err(m) = valid_package_name(&e.key) {
        v.at(e.key_line, e.key_col, format!("bad dependency name: {}", m));
        ok = false;
    } else if let Some(why) = reserved_reason(&e.key.replace('-', "_")) {
        v.at(e.key_line, e.key_col, format!("the dependency name `{}` is not allowed: {}", e.key, why));
        ok = false;
    }
    let ident = e.key.replace('-', "_");
    let source = match &e.value.value {
        Value::Str(s) => match VersionReq::parse(s) {
            Ok(req) => Some(DepSource::Registry { req }),
            Err(m) => {
                v.at(e.value.line, e.value.col, format!("bad version requirement for `{}`: {}", e.key, m));
                None
            }
        },
        Value::Table(entries) => dep_table(v, e, entries),
        other => {
            v.at(e.value.line, e.value.col, format!("the dependency `{}` must be a version string or an inline table, found {}", e.key, other.kind()));
            None
        }
    };
    match (ok, source) {
        (true, Some(source)) => Some(Dependency { name: e.key.clone(), ident, source, line: e.key_line }),
        _ => None,
    }
}

fn dep_table(v: &mut V, dep: &Entry, entries: &[Entry]) -> Option<DepSource> {
    let mut good = true;
    let find = |k: &str| entries.iter().find(|x| x.key == k);
    for x in entries {
        if !["path", "version", "git", "rev", "tag", "branch"].contains(&x.key.as_str()) {
            v.at(x.key_line, x.key_col, format!("unknown key `{}` in the dependency `{}`; the keys are path, version, git, rev, tag, branch", x.key, dep.key));
            good = false;
        }
    }
    let path = find("path");
    let git = find("git");
    if path.is_some() && git.is_some() {
        v.at(dep.value.line, dep.value.col, format!("the dependency `{}` has both `path` and `git`; choose one", dep.key));
        return None;
    }
    if path.is_none() && git.is_none() {
        v.at(dep.value.line, dep.value.col, format!("the dependency `{}` needs `path = \"...\"` or `git = \"...\"`", dep.key));
        return None;
    }
    let string = |v: &mut V, x: &Entry| -> Option<String> {
        match &x.value.value {
            Value::Str(s) if s.is_empty() => {
                v.at(x.value.line, x.value.col, format!("`{}` of the dependency `{}` is empty", x.key, dep.key));
                None
            }
            Value::Str(s) => Some(s.clone()),
            other => {
                v.at(x.value.line, x.value.col, format!("`{}` of the dependency `{}` must be a string, found {}", x.key, dep.key, other.kind()));
                None
            }
        }
    };
    if let Some(p) = path {
        for k in ["rev", "tag", "branch"] {
            if let Some(x) = find(k) {
                v.at(x.key_line, x.key_col, format!("`{}` belongs to a `git` dependency, but `{}` has a `path`", k, dep.key));
                good = false;
            }
        }
        let pv = string(v, p);
        if let Some(s) = &pv {
            if s.contains('\0') {
                v.at(p.value.line, p.value.col, format!("the path of `{}` contains a NUL character", dep.key));
                good = false;
            }
        }
        let req = match find("version") {
            None => None,
            Some(x) => match string(v, x) {
                None => {
                    good = false;
                    None
                }
                Some(s) => match VersionReq::parse(&s) {
                    Ok(r) => Some(r),
                    Err(m) => {
                        v.at(x.value.line, x.value.col, format!("bad version requirement for `{}`: {}", dep.key, m));
                        good = false;
                        None
                    }
                },
            },
        };
        return match (good, pv) {
            (true, Some(path)) => Some(DepSource::Path { path, req }),
            _ => None,
        };
    }
    let g = git.unwrap();
    if let Some(x) = find("version") {
        v.at(x.key_line, x.key_col, format!("`version` cannot be combined with `git` (Document 15 §8.7 allows it only with `path`); pin the dependency with `rev`, `tag` or `branch`"));
        good = false;
    }
    let url = string(v, g);
    if let Some(u) = &url {
        if u.starts_with('-') || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
            v.at(g.value.line, g.value.col, format!("the git URL of `{}` is not valid (no spaces or control characters, and it may not start with `-`)", dep.key));
            good = false;
        }
    }
    let refs: Vec<&Entry> = ["rev", "tag", "branch"].iter().filter_map(|k| find(k)).collect();
    if refs.len() > 1 {
        let names: Vec<String> = refs.iter().map(|x| format!("`{}`", x.key)).collect();
        v.at(refs[1].key_line, refs[1].key_col, format!("the dependency `{}` has {}; use only one of `rev`, `tag`, `branch`", dep.key, names.join(" and ")));
        good = false;
    }
    let mut reference = GitRef::Default;
    if let Some(x) = refs.first() {
        if let Some(s) = string(v, x) {
            match x.key.as_str() {
                "rev" => {
                    if is_hex40(&s) {
                        reference = GitRef::Rev(s);
                    } else {
                        v.at(x.value.line, x.value.col, format!("`rev` of `{}` must be a full 40-character lowercase hexadecimal commit id", dep.key));
                        good = false;
                    }
                }
                k => {
                    if git_word_ok(&s) {
                        reference = if k == "tag" { GitRef::Tag(s) } else { GitRef::Branch(s) };
                    } else {
                        v.at(x.value.line, x.value.col, format!("`{}` of `{}` is not a valid git name (no spaces, no leading `-`, none of `\\ ~ ^ : ? * [`)", k, dep.key));
                        good = false;
                    }
                }
            }
        } else {
            good = false;
        }
    }
    match (good, url) {
        (true, Some(url)) => Some(DepSource::Git { url, reference }),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------------ discovery

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    Binary,
    Library,
}

/// A module below the root: `path` is its module path; `file` is the `.mtn` file relative to the package
/// root with `/` separators, or `None` for a directory that is a pure namespace (no `<dir>.mtn` next to it).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceModule {
    pub path: Vec<String>,
    pub file: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Package {
    pub root: PathBuf,
    pub manifest: Manifest,
    pub kind: PackageKind,
    /// `main.mtn` or `lib.mtn`.
    pub root_file: String,
    /// Sorted by module path (deterministic, independent of the directory iteration order).
    pub modules: Vec<SourceModule>,
}

pub const SKIPPED_DIRS: &[&str] = &["target", "tests", "examples", "benches"];
const MAX_DEPTH: usize = 64;

pub fn valid_module_name(n: &str) -> bool {
    let mut cs = n.chars();
    match cs.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {}
        _ => return false,
    }
    cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn name_problem(shown: &str, what: &str, stem: &str, suggest_ext: &str) -> Option<String> {
    if !valid_module_name(stem) {
        let lower = stem.to_ascii_lowercase();
        let hint = if valid_module_name(&lower) && lower != stem {
            format!("rename it to `{}{}`", lower, suggest_ext)
        } else {
            "rename it".to_string()
        };
        return Some(format!(
            "{} `{}` cannot be a module: module names are lowercase ASCII letters, digits and `_`, not starting with a digit (Document 15 §8.1); {}",
            what, shown, hint
        ));
    }
    if let Some(why) = reserved_reason(stem) {
        return Some(format!("{} `{}` cannot be a module: {}; rename it (Document 15 §8.4)", what, shown, why));
    }
    None
}

/// Loads the package in `root` (a directory with a `mountain.toml`). All problems found are returned
/// together, in a deterministic order, each starting with the file or directory it is about.
pub fn load_package(root: &Path) -> Result<Package, Vec<String>> {
    let manifest = read_manifest(root)?;
    let mut errors: Vec<String> = Vec::new();
    let rshow = |p: &str| -> String {
        if p.is_empty() {
            root.display().to_string()
        } else {
            format!("{}/{}", root.display(), p)
        }
    };

    let has_main = root.join("main.mtn").is_file();
    let has_lib = root.join("lib.mtn").is_file();
    let (kind, root_file) = match (has_main, has_lib) {
        (true, false) => (PackageKind::Binary, "main.mtn"),
        (false, true) => (PackageKind::Library, "lib.mtn"),
        (true, true) => {
            errors.push(format!("{}: the package has both main.mtn and lib.mtn; a package is a binary (main.mtn) or a library (lib.mtn), not both (Document 15 §8.2)", rshow("")));
            (PackageKind::Binary, "main.mtn")
        }
        (false, false) => {
            errors.push(format!("{}: the package `{}` has neither main.mtn (binary) nor lib.mtn (library); add one of them (Document 15 §8.2)", rshow(""), manifest.name));
            (PackageKind::Binary, "main.mtn")
        }
    };

    let mut modules: Vec<SourceModule> = Vec::new();
    walk(root, "", &[], 0, &mut modules, &mut errors);

    // a directory `a/` with `a.mtn` is one module whose file is `a.mtn`
    let files: Vec<(Vec<String>, String)> = modules.iter().filter_map(|m| m.file.clone().map(|f| (m.path.clone(), f))).collect();
    for m in modules.iter_mut() {
        if m.file.is_none() {
            if let Some((_, f)) = files.iter().find(|(p, _)| *p == m.path) {
                m.file = Some(f.clone());
            }
        }
    }
    modules.sort();
    modules.dedup();
    // keep one entry per path (prefer the one with a file)
    let mut merged: Vec<SourceModule> = Vec::new();
    for m in modules {
        match merged.last_mut() {
            Some(last) if last.path == m.path => {
                if last.file.is_none() {
                    last.file = m.file;
                }
            }
            _ => merged.push(m),
        }
    }

    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(errors);
    }
    Ok(Package { root: root.to_path_buf(), manifest, kind, root_file: root_file.to_string(), modules: merged })
}

fn walk(root: &Path, rel: &str, prefix: &[String], depth: usize, out: &mut Vec<SourceModule>, errors: &mut Vec<String>) {
    let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
    let shown_dir = |sub: &str| -> String {
        let r = if rel.is_empty() { sub.to_string() } else { format!("{}/{}", rel, sub) };
        format!("{}/{}", root.display(), r)
    };
    if depth > MAX_DEPTH {
        errors.push(format!("{}: directories are nested more than {} levels deep", dir.display(), MAX_DEPTH));
        return;
    }
    let rd = match fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) => {
            errors.push(format!("{}: cannot read the directory: {}", dir.display(), e));
            return;
        }
    };
    let mut entries: Vec<(String, std::ffi::OsString)> = Vec::new();
    for ent in rd {
        match ent {
            Ok(ent) => {
                let os = ent.file_name();
                match os.to_str() {
                    Some(s) => entries.push((s.to_string(), os)),
                    None => errors.push(format!("{}: the name `{}` is not valid UTF-8; rename it (module names are ASCII)", dir.display(), os.to_string_lossy())),
                }
            }
            Err(e) => errors.push(format!("{}: cannot read a directory entry: {}", dir.display(), e)),
        }
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    for (name, os) in entries {
        if name.starts_with('.') {
            continue;
        }
        let full = dir.join(&os);
        let meta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: cannot inspect: {}", full.display(), e));
                continue;
            }
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            if SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            let is_mtn_or_dir = name.ends_with(".mtn") || fs::metadata(&full).map(|m| m.is_dir()).unwrap_or(true);
            if is_mtn_or_dir {
                errors.push(format!("{}: symbolic links inside a package are not supported; replace it with the real file or directory", shown_dir(&name)));
            }
            continue;
        }
        if ft.is_dir() {
            if rel.is_empty() && SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            // `target`, `tests`, ... are skipped at every level (Document 15 §8.1: below such a directory nothing counts)
            if SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            if let Some(p) = name_problem(&shown_dir(&name), "the directory", &name, "") {
                errors.push(p);
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(name.clone());
            out.push(SourceModule { path: path.clone(), file: None });
            let sub = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            walk(root, &sub, &path, depth + 1, out, errors);
        } else if ft.is_file() {
            let stem = match name.strip_suffix(".mtn") {
                Some(s) => s,
                None => continue,
            };
            if rel.is_empty() && (name == "main.mtn" || name == "lib.mtn") {
                continue; // the root file
            }
            if stem.is_empty() {
                continue;
            }
            if let Some(p) = name_problem(&shown_dir(&name), "the file", stem, ".mtn") {
                errors.push(p);
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(stem.to_string());
            let file = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            out.push(SourceModule { path, file: Some(file) });
        }
    }
}

impl Package {
    /// Deterministic text description (the hidden `mtnc __package` command and the tests print this).
    pub fn dump(&self) -> String {
        let mut s = String::new();
        let kind = match self.kind {
            PackageKind::Binary => "binary",
            PackageKind::Library => "library",
        };
        s.push_str(&format!("package {} {} ({})\n", self.manifest.name, self.manifest.version, kind));
        s.push_str(&format!("root: {}\n", self.root_file));
        s.push_str("modules:\n");
        for m in &self.modules {
            let p = m.path.join("::");
            match &m.file {
                Some(f) => s.push_str(&format!("  {} = {}\n", p, f)),
                None => s.push_str(&format!("  {} (namespace)\n", p)),
            }
        }
        s.push_str("dependencies:\n");
        for d in &self.manifest.dependencies {
            let src = match &d.source {
                DepSource::Registry { req } => format!("registry {}", req),
                DepSource::Path { path, req: None } => format!("path {}", path),
                DepSource::Path { path, req: Some(r) } => format!("path {} (needs {})", path, r),
                DepSource::Git { url, reference } => {
                    let r = match reference {
                        GitRef::Default => "default branch".to_string(),
                        GitRef::Rev(x) => format!("rev {}", x),
                        GitRef::Tag(x) => format!("tag {}", x),
                        GitRef::Branch(x) => format!("branch {}", x),
                    };
                    format!("git {} ({})", url, r)
                }
            };
            s.push_str(&format!("  {} as {} : {}\n", d.name, d.ident, src));
        }
        s.push_str(&format!("targets: native={} wasm={}\n", self.manifest.native, self.manifest.wasm));
        s
    }
}

#[allow(dead_code)]
fn _spanned_is_used(_: &Spanned) {}
