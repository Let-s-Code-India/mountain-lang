//! Name resolution (Document 15 §8.4, Document 17 §10.12; Phase 14 M2).
//!
//! Position in the pipeline: after **all** files of a package are parsed, before the drop check, the prelude
//! injection and the type checker. The input is one `ModuleSource` per file module; the output is ONE flat
//! `Program` in which every item has a unique, deterministic name, so every later pass sees an ordinary
//! single-file program.
//!
//! Data structures
//! * `Module` (the *module tree*): path, file, parent, inline flag, `children` (sub-modules, file or inline),
//!   `defs` (the *scope table* of the module: item name -> `DefId`) and `imports` (the module's `use` entries,
//!   each resolved lazily with a state so that cycles are detected).
//! * `Def`: one per declared item: its module, file, name, kind, written visibility and mangled name. This is
//!   the per-item memory of "which module / which file".
//! * `ResolveInfo`: what outlives the pass (module path -> file) so diagnostics of the later passes can be
//!   demangled and annotated with file and module.
//!
//! Mangling (Document 15 §8.14): an item of the root module keeps its name; an item of module `a::bc` named
//! `f` becomes `f_M1a2bc` (`_M`, then every module segment as `<length><segment>`). The scheme is injective
//! (the length prefix makes the segments unambiguous, and a user item name may not contain `_M<digit>`), it
//! contains only letters, digits and `_` (so it never collides with a derived name, which uses `$` or a `__`
//! prefix), and it keeps the first character of the item name (some later passes look at the case of the
//! first letter to recognise constructors).

use crate::ast::*;
use crate::desugar::{block_children, expr_children, Child};
use crate::known;
use crate::token::{Keyword, Span};
use crate::visibility::{accessible, advice, local_path, local_text, module_text, package_of, same_package, scope_text, Members, MethodInfo, StructInfo};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub type DefId = usize;

/// One file module of the input (`path` empty = the root module).
pub struct ModuleSource {
    pub path: Vec<String>,
    /// File name as shown in diagnostics (`None` for a directory that is a pure namespace).
    pub file: Option<String>,
    pub items: Vec<Item>,
}

/// One package of the build (Phase 14 M4). Index 0 of the list given to `resolve_packages` is the package being
/// built (its modules keep their paths); every other package lives below the global path segment `@<ident>`.
pub struct PackageUnit {
    /// the name in `[package]` (may contain `-`)
    pub name: String,
    /// the identifier form of the name (`-` -> `_`); the mangling and the `@` path segment use it
    pub ident: String,
    /// how the package's location is shown (`../lib`)
    pub display: String,
    pub sources: Vec<ModuleSource>,
    /// `[dependencies]`: identifier an `import` uses -> index of the package in the list
    pub deps: BTreeMap<String, usize>,
}

/// What the resolver remembers about each package.
struct PkgRec {
    name: String,
    root_module: usize,
    deps: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Def(DefId),
    Module(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportState {
    Pending,
    Resolving,
    Done(Target),
    Failed,
}

struct Import {
    segs: Vec<String>,
    name: String,
    vis: Visibility,
    span: Span,
    state: ImportState,
    /// How widely the imported item is visible at its own declaration (the ceiling of a re-export; M3).
    eff: u8,
    /// an `import` of a dependency package (already resolved; `use` paths may start at it)
    is_pkg: bool,
}

/// One name found in a module: what it is, how it was declared, and where.
struct Entry {
    target: Target,
    vis: Visibility,
    /// visibility ceiling of what the entry stands for (an import: the narrowest link of its chain)
    eff: u8,
    /// "function", "struct", ..., "module" or "use declaration"
    kind: &'static str,
    owner: usize,
    span: Span,
}

/// Where a name was written, for the place of an access error.
#[derive(Clone, Copy)]
enum Site {
    /// a `use` declaration of module `m` at `span`
    Use(usize, Span),
    /// the item being walked (`cur_mod`, `cur_span`)
    Body,
}

/// What a `pub` item's signature may mention (Document 15 §8.5): every type must be at least this visible.
#[derive(Clone)]
struct SigCtx {
    rank: u8,
    /// e.g. "the function `f`"
    desc: String,
    /// "pub" or "pub(package)"
    word: &'static str,
}

struct MethodRec {
    module: usize,
    vis: Visibility,
    span: Span,
}

pub struct Module {
    pub path: Vec<String>,
    pub file: Option<String>,
    pub parent: Option<usize>,
    pub inline: bool,
    pub children: BTreeMap<String, usize>,
    pub defs: BTreeMap<String, DefId>,
    imports: Vec<Import>,
    /// Written visibility of an inline `mod`; a file or directory module is `pub` (Document 15 §2.1: `use a::b::X`
    /// reaches `a/b.mtn` from anywhere; what is hidden is the items inside).
    pub vis: Visibility,
    /// Index of the package this module belongs to (0 = the package being built).
    pub package: usize,
}

pub struct Def {
    pub module: usize,
    pub name: String,
    pub kind: &'static str,
    pub vis: Visibility,
    pub mangled: String,
    pub span: Span,
    /// named fields (or `0`, `1`, .. of a tuple struct) with their written visibility
    pub fields: Vec<(String, Visibility)>,
    pub tuple: bool,
}

/// What stays after the pass: enough to demangle and to locate messages of later passes.
#[derive(Debug, Clone, Default)]
pub struct ResolveInfo {
    pub single_file: bool,
    /// module path -> file (an inline module reports the file of its enclosing file module)
    pub files: BTreeMap<Vec<String>, Option<String>>,
    /// struct fields and inherent methods with their visibility (checked after the type checker; M3)
    pub members: Members,
    /// names defined only inside `#target` blocks of the other target -> that target (Document 21 §9.14 rule 3)
    pub dropped: BTreeMap<String, String>,
}

pub struct Resolved {
    pub program: Program,
    pub info: ResolveInfo,
}

// ------------------------------------------------------------------------------------------------ mangling

pub fn mangle(module_path: &[String], name: &str) -> String {
    if module_path.is_empty() {
        return name.to_string();
    }
    let mut s = String::with_capacity(name.len() + 12);
    s.push_str(name);
    let local = match package_of(module_path) {
        Some(pkg) => {
            // an item of a dependency package: `_Q<len><package identifier>`, then its modules
            s.push_str("_Q");
            s.push_str(&pkg.len().to_string());
            s.push_str(pkg);
            &module_path[1..]
        }
        None => module_path,
    };
    if !local.is_empty() {
        s.push_str("_M");
        for seg in local {
            s.push_str(&seg.len().to_string());
            s.push_str(seg);
        }
    }
    s
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn marker_at(b: &[u8], i: usize) -> Option<u8> {
    if i + 2 < b.len() && b[i] == b'_' && (b[i + 1] == b'M' || b[i + 1] == b'Q') && b[i + 2].is_ascii_digit() {
        Some(b[i + 1])
    } else {
        None
    }
}

/// Parses `<len><segment>` pairs starting at `pos`; returns the segments and the new position.
fn parse_segments(s: &str, mut pos: usize, segs: &mut Vec<String>) -> usize {
    let b = s.as_bytes();
    loop {
        let mut j = pos;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == pos {
            break;
        }
        let n: usize = match s[pos..j].parse() {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 || j + n > b.len() || !s.is_char_boundary(j + n) {
            break;
        }
        let seg = &s[j..j + n];
        if !crate::package::valid_module_name(seg) {
            break;
        }
        segs.push(seg.to_string());
        pos = j + n;
    }
    pos
}

/// Parses a mangled name at the start of `s` (which begins at the item name). Returns
/// (item name, global module path, bytes consumed) if `s` starts with one.
fn parse_mangled(s: &str) -> Option<(String, Vec<String>, usize)> {
    let b = s.as_bytes();
    // the item name runs up to the first `_M<digit>` / `_Q<digit>`
    let mut i = 0;
    let (name_end, marker) = loop {
        if i + 2 >= b.len() {
            return None;
        }
        if let Some(m) = marker_at(b, i) {
            break (i, m);
        }
        if !is_ident_char(b[i] as char) {
            return None;
        }
        i += 1;
    };
    if name_end == 0 {
        return None;
    }
    let mut pos = name_end + 2;
    let mut segs: Vec<String> = Vec::new();
    if marker == b'Q' {
        // package identifier: `<len><ident>`
        let mut j = pos;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let n: usize = s[pos..j].parse().ok()?;
        if n == 0 || j + n > b.len() || !s.is_char_boundary(j + n) {
            return None;
        }
        let ident = &s[j..j + n];
        if !crate::package::valid_module_name(ident) {
            return None;
        }
        segs.push(format!("@{}", ident));
        pos = j + n;
        if marker_at(b, pos) == Some(b'M') {
            pos = parse_segments(s, pos + 2, &mut segs);
        }
    } else {
        pos = parse_segments(s, pos, &mut segs);
        if segs.is_empty() {
            return None;
        }
    }
    Some((s[..name_end].to_string(), segs, pos))
}

/// The plain item name of a (possibly mangled) item name: `helper_M7network` -> `helper` (Document 21 §9.3: the
/// export name is the plain item name).
pub fn plain_name(mangled: &str) -> String {
    match parse_mangled(mangled) {
        Some((name, _, used)) if used == mangled.len() => name,
        _ => mangled.to_string(),
    }
}

/// Replaces every mangled name in `text` by its source form (`helper_M7network` -> `network::helper`).
pub fn demangle(text: &str) -> String {
    if !text.contains("_M") && !text.contains("_Q") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut k = 0;
    while k < chars.len() {
        let (bi, c) = chars[k];
        // a mangled name starts at an identifier start that is not preceded by an identifier character
        let prev_is_ident = k > 0 && is_ident_char(chars[k - 1].1);
        if !prev_is_ident && (c.is_ascii_alphabetic() || c == '_') {
            if let Some((name, segs, used)) = parse_mangled(&text[bi..]) {
                let shown: Vec<String> = segs.iter().map(|x| x.strip_prefix('@').unwrap_or(x).to_string()).collect();
                out.push_str(&shown.join("::"));
                out.push_str("::");
                out.push_str(&name);
                // skip `used` bytes
                let end = bi + used;
                while k < chars.len() && chars[k].0 < end {
                    k += 1;
                }
                continue;
            }
        }
        out.push(c);
        k += 1;
    }
    out
}

/// The module path encoded in the first mangled name found in `text` (an item name or a diagnostic's context).
pub fn module_of_text(text: &str) -> Option<Vec<String>> {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 2 < b.len() {
        if marker_at(b, i).is_some() {
            // find the start of the identifier
            let mut st = i;
            while st > 0 && is_ident_char(b[st - 1] as char) {
                st -= 1;
            }
            if let Some((_, segs, _)) = parse_mangled(&text[st..]) {
                return Some(segs);
            }
        }
        i += 1;
    }
    None
}

impl ResolveInfo {
    /// The file of module `path` (inline modules report the file of their enclosing file module).
    pub fn locate_module(&self, path: &[String]) -> (Option<String>, Vec<String>) {
        (self.file_of_path(path), path.to_vec())
    }

    /// The file of module `path`; a pure namespace directory falls back to the root file of its package.
    fn file_of_path(&self, path: &[String]) -> Option<String> {
        let root: Vec<String> = if package_of(path).is_some() { path[..1].to_vec() } else { Vec::new() };
        self.files.get(path).cloned().flatten().or_else(|| self.files.get(&root).cloned().flatten())
    }

    /// The file and module path of a diagnostic whose context (function name) is `ctx`; `None` when the context is a
    /// method name that several modules declare (better to say nothing than to name the wrong file).
    pub fn locate(&self, ctx: &str) -> Option<(Option<String>, Vec<String>)> {
        let path = match module_of_text(ctx) {
            Some(p) => p,
            None => {
                // an unmangled context: a root function, or a method (methods are not mangled)
                let name = ctx.rsplit("::").next().unwrap_or(ctx);
                let mut mods: BTreeSet<Vec<String>> = self.members.method_modules.get(name).cloned().unwrap_or_default();
                if self.members.root_functions.contains(name) || mods.is_empty() {
                    mods.insert(Vec::new());
                }
                if mods.len() != 1 {
                    return None;
                }
                mods.into_iter().next().unwrap()
            }
        };
        let file = self.file_of_path(&path);
        Some((file, path))
    }

    /// Demangles one diagnostic and, for a package, adds `--> file (module a::b)` to type and borrow errors.
    pub fn annotate(&self, msg: &str) -> String {
        let text = self.annotate_inner(msg);
        // Document 21 §9.14 rule 3: say where a missing name is defined
        if !self.dropped.is_empty() {
            let first_end = text.find('\n').unwrap_or(text.len());
            let first = &text[..first_end];
            if ["undefined", "unknown", "not defined", "not found", "cannot find"].iter().any(|w| first.contains(w)) {
                for (name, tn) in &self.dropped {
                    if first.contains(&format!("`{}`", name)) {
                        return format!("{} (it is defined only under `#target({})`){}", first, tn, &text[first_end..]);
                    }
                }
            }
        }
        text
    }

    fn annotate_inner(&self, msg: &str) -> String {
        let shown = demangle(msg);
        if self.single_file {
            return shown;
        }
        for prefix in ["type error in `", "borrow error in `"] {
            if let Some(rest) = msg.strip_prefix(prefix) {
                if let Some(end) = rest.find("`:") {
                    let Some((file, path)) = self.locate(&rest[..end]) else {
                        return format!("{}\n  --> (several modules declare a method of this name; the module is not known)", shown);
                    };
                    let module = if local_path(&path).is_empty() { "root module".to_string() } else { format!("module {}", local_text(&path)) };
                    return match file {
                        Some(f) => format!("{}\n  --> {} ({})", shown, f, module),
                        None => format!("{}\n  --> ({})", shown, module),
                    };
                }
            }
        }
        shown
    }
}

// ------------------------------------------------------------------------------------------------ the resolver

struct Resolver {
    modules: Vec<Module>,
    defs: Vec<Def>,
    by_path: BTreeMap<Vec<String>, usize>,
    errors: Vec<String>,
    single: bool,
    pkgs: Vec<PkgRec>,
    // walking state
    cur_mod: usize,
    cur_span: Span,
    cur_item: String,
    generics: Vec<HashSet<String>>,
    locals: Vec<HashSet<String>>,
    nested: Vec<HashSet<String>>,
    resolving_stack: Vec<(usize, usize)>,
    /// items kept per module (after `mod`/`use`/`import` are removed)
    kept: HashMap<usize, Vec<Item>>,
    /// inherent methods per (type, method name), from every `impl` block (visibility checks, M3)
    impl_methods: HashMap<(usize, String), Vec<MethodRec>>,
    /// per type: method names that trait impls provide (not checked as inherent methods)
    trait_provided: HashMap<usize, HashSet<String>>,
    /// what the signature being walked may mention (None: no constraint)
    sig: Option<SigCtx>,
    mod_arcs: HashMap<usize, std::sync::Arc<Vec<String>>>,
    method_mods: BTreeMap<String, BTreeSet<Vec<String>>>,
}

fn kind_of(k: &ItemKind) -> Option<(&'static str, &str)> {
    Some(match k {
        ItemKind::Fn(d) => ("function", &d.name),
        ItemKind::Struct(d) => ("struct", &d.name),
        ItemKind::Enum(d) => ("enum", &d.name),
        ItemKind::Trait(d) => ("trait", &d.name),
        ItemKind::Const(d) => ("constant", &d.name),
        ItemKind::Static(d) => ("static", &d.name),
        ItemKind::TypeAlias(d) => ("type alias", &d.name),
        ItemKind::Actor(d) => ("actor", &d.name),
        ItemKind::Table(d) => ("table", &d.name),
        ItemKind::Ui(d) => ("ui", &d.name),
        ItemKind::Component(d) => ("component", &d.name),
        ItemKind::Server(d) => ("server", &d.name),
        ItemKind::Schema(d) => ("schema", &d.name),
        ItemKind::Index(d) => ("index", &d.name),
        _ => return None,
    })
}

fn set_name(k: &mut ItemKind, new: String) {
    match k {
        ItemKind::Fn(d) => d.name = new,
        ItemKind::Struct(d) => d.name = new,
        ItemKind::Enum(d) => d.name = new,
        ItemKind::Trait(d) => d.name = new,
        ItemKind::Const(d) => d.name = new,
        ItemKind::Static(d) => d.name = new,
        ItemKind::TypeAlias(d) => d.name = new,
        ItemKind::Actor(d) => d.name = new,
        ItemKind::Table(d) => d.name = new,
        ItemKind::Ui(d) => d.name = new,
        ItemKind::Component(d) => d.name = new,
        ItemKind::Server(d) => d.name = new,
        ItemKind::Schema(d) => d.name = new,
        ItemKind::Index(d) => d.name = new,
        _ => {}
    }
}

fn contains_mangle_marker(name: &str) -> bool {
    let b = name.as_bytes();
    (0..b.len().saturating_sub(2)).any(|i| marker_at(b, i).is_some())
}

/// The keyword that declares an item of this kind (for advice such as `pub fn f`).
fn keyword_of(kind: &str) -> &'static str {
    match kind {
        "function" => "fn",
        "struct" => "struct",
        "enum" => "enum",
        "trait" => "trait",
        "constant" => "const",
        "static" => "static",
        "type alias" => "type",
        "actor" => "actor",
        "table" => "table",
        "ui" => "ui",
        "component" => "component",
        "server" => "server",
        "schema" => "schema",
        "index" => "index",
        _ => "item",
    }
}

fn path_text(segs: &[String]) -> String {
    segs.join("::")
}

impl Resolver {
    fn new(single: bool) -> Resolver {
        Resolver {
            modules: Vec::new(),
            defs: Vec::new(),
            by_path: BTreeMap::new(),
            errors: Vec::new(),
            single,
            pkgs: Vec::new(),
            cur_mod: 0,
            cur_span: Span { line: 0, col: 0 },
            cur_item: String::new(),
            generics: Vec::new(),
            locals: Vec::new(),
            nested: Vec::new(),
            resolving_stack: Vec::new(),
            kept: HashMap::new(),
            impl_methods: HashMap::new(),
            trait_provided: HashMap::new(),
            sig: None,
            mod_arcs: HashMap::new(),
            method_mods: BTreeMap::new(),
        }
    }

    // ---- diagnostics

    fn where_is(&self, m: usize) -> String {
        if self.single {
            return format!("{}", self.cur_span);
        }
        let md = &self.modules[m];
        let module = if local_path(&md.path).is_empty() { "root module".to_string() } else { format!("module {}", local_text(&md.path)) };
        match self.file_of(m) {
            Some(f) => format!("{}:{} ({})", f, self.cur_span, module),
            None => format!("{} ({})", self.cur_span, module),
        }
    }

    fn file_of(&self, mut m: usize) -> Option<String> {
        loop {
            let md = &self.modules[m];
            if !md.inline {
                return md.file.clone();
            }
            match md.parent {
                Some(p) => m = p,
                None => return md.file.clone(),
            }
        }
    }

    fn error_at(&mut self, m: usize, span: Span, msg: String) {
        let saved = self.cur_span;
        self.cur_span = span;
        let loc = self.where_is(m);
        self.cur_span = saved;
        self.errors.push(format!("error: {} --> {}", msg, loc));
    }

    fn error(&mut self, msg: String) {
        let (m, s) = (self.cur_mod, self.cur_span);
        let ctx = if self.cur_item.is_empty() { String::new() } else { format!(" (in `{}`)", self.cur_item) };
        self.error_at(m, s, format!("{}{}", msg, ctx));
    }

    fn module_display(&self, m: usize) -> String {
        module_text(&self.modules[m].path)
    }

    // ---- module tree

    fn new_module(&mut self, path: Vec<String>, file: Option<String>, parent: Option<usize>, inline: bool, vis: Visibility, package: usize) -> usize {
        let id = self.modules.len();
        self.modules.push(Module { path: path.clone(), file, parent, inline, children: BTreeMap::new(), defs: BTreeMap::new(), imports: Vec::new(), vis, package });
        self.by_path.insert(path, id);
        id
    }

    /// The module for `path`, creating missing ancestors as namespace modules.
    fn ensure_module(&mut self, path: &[String]) -> usize {
        if let Some(&id) = self.by_path.get(path) {
            return id;
        }
        let parent = self.ensure_module(&path[..path.len() - 1]);
        let pkg = self.modules[parent].package;
        let id = self.new_module(path.to_vec(), None, Some(parent), false, Visibility::Pub, pkg);
        self.modules[parent].children.insert(path[path.len() - 1].clone(), id);
        id
    }

    fn check_module_name(&mut self, m: usize, name: &str, span: Span) {
        if name == "std" {
            self.error_at(m, span, format!("reserved name: a module cannot be named `std` (it is the standard library; Document 15 §8.4)"));
        } else if known::is_compiler_known(name) {
            self.error_at(m, span, format!("reserved name: a module cannot be named `{}` (a compiler-known name; Document 15 §8.4)", name));
        } else if let Some(k) = Keyword::from_str(name) {
            if k.is_syntax_keyword() {
                self.error_at(m, span, format!("reserved name: `{}` is a keyword and cannot be a module name", name));
            }
        } else if !crate::package::valid_module_name(name) {
            self.error_at(m, span, format!("`{}` cannot be a module name: module names are lowercase ASCII letters, digits and `_`, not starting with a digit", name));
        }
    }

    // ---- collection

    /// Registers the declarations of `items` in module `m`; returns the items that stay in the program.
    fn collect(&mut self, m: usize, items: Vec<Item>) -> Vec<Item> {
        let mut kept = Vec::new();
        for mut item in items {
            let span = item.span;
            match item.kind {
                ItemKind::Mod(md) => {
                    self.check_module_name(m, &md.name, span);
                    let mut path = self.modules[m].path.clone();
                    path.push(md.name.clone());
                    if let Some(prev) = self.modules[m].children.get(&md.name).copied() {
                        let what = if self.modules[prev].inline { "another inline `mod`" } else { "a file or directory of that name" };
                        self.error_at(m, span, format!("the module `{}` is declared twice in {}: `mod {}` collides with {} (a module is a file, a directory or an inline `mod`, never two of them; Document 15 §8.2)", md.name, self.module_display(m), md.name, what));
                        continue;
                    }
                    let pkg = self.modules[m].package;
                    let child = self.new_module(path, None, Some(m), true, item.visibility, pkg);
                    self.modules[m].children.insert(md.name.clone(), child);
                    let inner = self.collect(child, md.items);
                    self.kept.entry(child).or_default().extend(inner);
                }
                ItemKind::Use(u) => {
                    let vis = item.visibility.clone();
                    if u.items.is_empty() {
                        let name = u.alias.clone().unwrap_or_else(|| u.path.last().cloned().unwrap_or_default());
                        self.modules[m].imports.push(Import { segs: u.path.clone(), name, vis, span, state: ImportState::Pending, eff: 2, is_pkg: false });
                    } else {
                        for n in &u.items {
                            let mut segs = u.path.clone();
                            segs.push(n.name.clone());
                            let name = n.alias.clone().unwrap_or_else(|| n.name.clone());
                            self.modules[m].imports.push(Import { segs, name, vis: vis.clone(), span, state: ImportState::Pending, eff: 2, is_pkg: false });
                        }
                    }
                }
                ItemKind::Import(i) => {
                    let ident = i.name.replace('-', "_");
                    let pkg = self.modules[m].package;
                    if self.single {
                        self.error_at(m, span, format!("`import {};` needs a package: create a `mountain.toml` next to the file and list `{}` in `[dependencies]` (Document 15 §8.6)", i.name, i.name));
                    } else if let Some(&target) = self.pkgs[pkg].deps.get(&ident) {
                        let name = match &i.alias {
                            Some(a) => a.clone(),
                            None => ident.clone(),
                        };
                        if i.alias.is_some() {
                            self.check_module_name(m, &name, span);
                        }
                        let root = self.pkgs[target].root_module;
                        self.modules[m].imports.push(Import { segs: vec![ident], name, vis: Visibility::Private, span, state: ImportState::Done(Target::Module(root)), eff: 0, is_pkg: true });
                    } else {
                        let manifest = if pkg == 0 { "mountain.toml".to_string() } else { format!("the mountain.toml of package `{}`", self.pkgs[pkg].name) };
                        self.error_at(m, span, format!("`import {};`: `{}` is not listed in `[dependencies]` of {}; add `{} = {{ path = \"...\" }}` there (Document 15 §8.6)", i.name, i.name, manifest, i.name));
                    }
                }
                ItemKind::TargetBlock(kind, inner) => {
                    let inner = self.collect(m, inner);
                    kept.push(Item { attrs: item.attrs, visibility: item.visibility, kind: ItemKind::TargetBlock(kind, inner), span, module: None });
                }
                ItemKind::Impl(_) => kept.push(item),
                _ => {
                    if let Some((kind, name)) = kind_of(&item.kind) {
                        let name = name.to_string();
                        if contains_mangle_marker(&name) {
                            self.error_at(m, span, format!("reserved name: `{}` contains `_M` or `_Q` followed by a digit, which the compiler uses to name the items of modules and packages; rename it", name));
                        }
                        let mangled = mangle(&self.modules[m].path, &name);
                        let id = self.defs.len();
                        let (fields, tuple) = match &item.kind {
                            ItemKind::Struct(s) => match &s.body {
                                StructBody::Named(fs) => (fs.iter().map(|f| (f.name.clone(), f.visibility)).collect(), false),
                                StructBody::Tuple(ts) => ((0..ts.len()).map(|i| (i.to_string(), s.tuple_vis.get(i).copied().unwrap_or(Visibility::Private))).collect(), true),
                                StructBody::Unit => (Vec::new(), false),
                            },
                            _ => (Vec::new(), false),
                        };
                        self.defs.push(Def { module: m, name: name.clone(), kind, vis: item.visibility, mangled: mangled.clone(), span, fields, tuple });
                        // two items of one module with the same name are reported by the type checker as before;
                        // the first one is the one paths resolve to
                        self.modules[m].defs.entry(name).or_insert(id);
                        set_name(&mut item.kind, mangled);
                    }
                    kept.push(item);
                }
            }
        }
        kept
    }

    /// After collection: a name may be declared once per module among {sub-module, item, `use`}.
    fn check_declarations(&mut self) {
        for m in 0..self.modules.len() {
            let mut seen: HashMap<String, (&'static str, Span)> = HashMap::new();
            let mut problems: Vec<(Span, String)> = Vec::new();
            let md = &self.modules[m];
            for name in md.children.keys() {
                seen.insert(name.clone(), ("a module", Span { line: 0, col: 0 }));
            }
            for (name, &d) in &md.defs {
                let df = &self.defs[d];
                if let Some((what, _)) = seen.get(name) {
                    problems.push((df.span, format!("`{}` is declared as {} and as {} `{}` in {}; module names and item names share one namespace (Document 15 §8.2)", name, what, df.kind, name, self.module_display(m))));
                } else {
                    seen.insert(name.clone(), (df.kind, df.span));
                }
            }
            for imp in &md.imports {
                if let Some((what, _)) = seen.get(&imp.name) {
                    let msg = if *what == "an import" {
                        format!("`{}` is imported twice in {}: two `use`/`import` declarations bring in the same name (rename one with `as`; Document 15 §8.4)", imp.name, self.module_display(m))
                    } else if *what == "a module" {
                        format!("`{}` is imported by this `use` but a module `{}` already exists in {}; there is no shadowing between them (rename the import with `as`; Document 15 §8.4)", imp.name, imp.name, self.module_display(m))
                    } else {
                        format!("`{}` is imported by this `use` but {} `{}` already exists in {}; there is no shadowing between them (rename the import with `as`; Document 15 §8.4)", imp.name, what.trim_start_matches("a "), imp.name, self.module_display(m))
                    };
                    problems.push((imp.span, msg));
                } else {
                    seen.insert(imp.name.clone(), ("an import", imp.span));
                }
            }
            for (span, msg) in problems {
                self.error_at(m, span, msg);
            }
        }
    }

    // ---- lookup

    fn lookup_in_module(&mut self, m: usize, name: &str) -> Option<Target> {
        if let Some(&c) = self.modules[m].children.get(name) {
            return Some(Target::Module(c));
        }
        if let Some(&d) = self.modules[m].defs.get(name) {
            return Some(Target::Def(d));
        }
        if let Some(idx) = self.modules[m].imports.iter().position(|i| i.name == name) {
            return self.resolve_import(m, idx);
        }
        None
    }

    fn target_rank(&self, t: Target) -> u8 {
        match t {
            Target::Def(d) => self.defs[d].vis.rank(),
            Target::Module(m) => self.modules[m].vis.rank(),
        }
    }

    fn target_kind(&self, t: Target) -> (&'static str, Visibility) {
        match t {
            Target::Def(d) => (self.defs[d].kind, self.defs[d].vis),
            Target::Module(m) => ("module", self.modules[m].vis),
        }
    }

    /// Like `lookup_in_module`, but keeps what the visibility rules need to know about the entry.
    fn lookup_entry(&mut self, m: usize, name: &str) -> Option<Entry> {
        if let Some(&c) = self.modules[m].children.get(name) {
            let v = self.modules[c].vis;
            return Some(Entry { target: Target::Module(c), vis: v, eff: v.rank(), kind: "module", owner: m, span: Span { line: 0, col: 0 } });
        }
        if let Some(&d) = self.modules[m].defs.get(name) {
            let df = &self.defs[d];
            return Some(Entry { target: Target::Def(d), vis: df.vis, eff: df.vis.rank(), kind: df.kind, owner: m, span: df.span });
        }
        if let Some(idx) = self.modules[m].imports.iter().position(|i| i.name == name) {
            let t = self.resolve_import(m, idx)?;
            let imp = &self.modules[m].imports[idx];
            return Some(Entry { target: t, vis: imp.vis, eff: imp.eff, kind: "use declaration", owner: m, span: imp.span });
        }
        None
    }

    /// May module `from` use `e`, found in module `e.owner` under the name `name` (written as `path`)?
    /// Reports the violation (and returns false); resolution carries on either way, so one mistake gives one error.
    fn check_access(&mut self, e: &Entry, name: &str, path: &str, from: usize, site: Site) -> bool {
        let opath = self.modules[e.owner].path.clone();
        let fpath = self.modules[from].path.clone();
        if accessible(e.vis, &opath, &fpath) {
            return true;
        }
        let same_pkg = same_package(&opath, &fpath);
        let decl = match self.file_of(e.owner) {
            Some(f) if !self.single && e.span.line > 0 => format!(" (declared in {}:{})", f, e.span),
            _ => String::new(),
        };
        let kw = keyword_of(e.kind);
        let msg = if e.kind == "use declaration" {
            if e.vis == Visibility::PubPackage {
                format!(
                    "`{}` is a `pub(package) use` declaration of {}{}, visible only inside its own package, so {} cannot reach it through the path `{}`; re-export it with `pub use` (Document 15 §8.5)",
                    name, module_text(&opath), decl, module_text(&fpath), path
                )
            } else {
                format!(
                    "`{}` is only a private `use` declaration of {}{}, so {} cannot reach it through the path `{}`; re-export it there with `pub use` / `pub(package) use`, or import the item itself (Document 15 §8.5)",
                    name, module_text(&opath), decl, module_text(&fpath), path
                )
            }
        } else {
            let written = if e.kind == "module" { format!("mod {}", name) } else { format!("{} {}", kw, name) };
            format!(
                "the {} `{}` is {}{}, so {} cannot use it (path `{}`); {} (Document 15 §8.5)",
                e.kind, name, scope_text(e.vis, &opath, !same_pkg), decl, module_text(&fpath), path,
                advice(e.vis, same_pkg, &written)
            )
        };
        match site {
            Site::Use(m, span) => self.error_at(m, span, msg),
            Site::Body => self.error(msg),
        }
        false
    }

    /// An `import` of a package written in module `m` under `name` (a `use` path may start at it).
    fn pkg_import(&self, m: usize, name: &str) -> Option<Target> {
        self.modules[m].imports.iter().find(|i| i.is_pkg && i.name == name).and_then(|i| match i.state {
            ImportState::Done(t) => Some(t),
            _ => None,
        })
    }

    fn lookup_in_module_no_imports(&self, m: usize, name: &str) -> Option<Target> {
        if let Some(&c) = self.modules[m].children.get(name) {
            return Some(Target::Module(c));
        }
        self.modules[m].defs.get(name).map(|&d| Target::Def(d))
    }

    /// First segment of a path or a single name, seen from module `from`: the module, its enclosing inline
    /// modules up to the file module (with their `use`s when `with_imports`), then the package root.
    fn lookup_first(&mut self, from: usize, name: &str, with_imports: bool) -> Option<Target> {
        let mut m = from;
        loop {
            let found = if with_imports { self.lookup_in_module(m, name) } else { self.lookup_in_module_no_imports(m, name).or_else(|| self.pkg_import(m, name)) };
            if found.is_some() {
                return found;
            }
            if !self.modules[m].inline {
                break;
            }
            match self.modules[m].parent {
                Some(p) => m = p,
                None => break,
            }
        }
        // the package root: a top-level module or an item of the root module
        let root = self.pkgs[self.modules[from].package].root_module;
        self.lookup_in_module_no_imports(root, name)
    }

    fn resolve_import(&mut self, m: usize, idx: usize) -> Option<Target> {
        match self.modules[m].imports[idx].state {
            ImportState::Done(t) => return Some(t),
            ImportState::Failed => return None,
            ImportState::Resolving => {
                // a cycle: report it once, with the chain
                let mut chain: Vec<String> = Vec::new();
                let start = self.resolving_stack.iter().position(|&(a, b)| a == m && b == idx).unwrap_or(0);
                for &(a, b) in &self.resolving_stack[start..] {
                    let imp = &self.modules[a].imports[b];
                    chain.push(format!("{}", path_text(&imp.segs)));
                }
                chain.push(path_text(&self.modules[m].imports[idx].segs));
                let span = self.modules[m].imports[idx].span;
                self.error_at(m, span, format!("cycle of imports: {} (none of these `use` declarations reaches a real item)", chain.join(" -> ")));
                self.modules[m].imports[idx].state = ImportState::Failed;
                return None;
            }
            ImportState::Pending => {}
        }
        self.modules[m].imports[idx].state = ImportState::Resolving;
        self.resolving_stack.push((m, idx));
        let segs = self.modules[m].imports[idx].segs.clone();
        let span = self.modules[m].imports[idx].span;
        let result = self.resolve_use_path(m, &segs, span);
        self.resolving_stack.pop();
        // a cycle found deeper may already have marked this entry as failed
        if self.modules[m].imports[idx].state == ImportState::Failed {
            return None;
        }
        match result {
            Some((t, eff, kind, tvis)) => {
                // a re-export may not be wider than the item (Document 15 §8.5)
                let ivis = self.modules[m].imports[idx].vis;
                if ivis.rank() > eff {
                    let name = self.modules[m].imports[idx].name.clone();
                    let narrower = if eff == 1 { "pub(package) use" } else { "use" };
                    let what = if kind == "use declaration" { "the `use` declaration it names".to_string() } else { format!("the {}", kind) };
                    let msg = format!(
                        "`{} use {}` re-exports `{}` more widely than it is visible: {} is only {}; a re-export cannot be wider than the item itself (Document 15 §8.5); write `{} {}` or make the item `pub` first",
                        ivis.written(), path_text(&segs), name, what, tvis.written(), narrower, path_text(&segs)
                    );
                    self.error_at(m, span, msg);
                }
                self.modules[m].imports[idx].eff = ivis.rank().min(eff);
                self.modules[m].imports[idx].state = ImportState::Done(t);
                Some(t)
            }
            None => {
                self.modules[m].imports[idx].state = ImportState::Failed;
                None
            }
        }
    }

    /// Resolves the path of a `use` declaration written in module `m`.
    fn resolve_use_path(&mut self, m: usize, segs: &[String], span: Span) -> Option<(Target, u8, &'static str, Visibility)> {
        let text = path_text(segs);
        let first = &segs[0];
        if matches!(first.as_str(), "self" | "super" | "crate") {
            self.error_at(m, span, format!("`use {}`: paths start at the package root; there is no `self`, `super` or `crate` (Document 15 §8.4)", text));
            return None;
        }
        if first == "std" {
            self.error_at(m, span, format!("`use {}`: the standard library is not yet supported — Phase 16 (Document 15 §8.4)", text));
            return None;
        }
        let t = match self.lookup_first(m, first, false) {
            Some(t) => t,
            None => {
                if known::is_compiler_known(first) {
                    self.error_at(m, span, format!("`use {}`: `{}` is a compiler-known name and works everywhere without `use`", text, first));
                } else {
                    let hint = if self.single {
                        format!(" (a single `.mtn` file has no other files: to use code from other files create a `mountain.toml`; Document 15 §8.3)")
                    } else {
                        String::new()
                    };
                    self.error_at(m, span, format!("`use {}`: unknown module or item `{}`: paths start at the package root{}", text, first, hint));
                }
                return None;
            }
        };
        let mut cur = t;
        let mut i = 1;
        let (mut last_kind, mut last_vis) = self.target_kind(t);
        let mut last_eff = self.target_rank(t);
        loop {
            match cur {
                Target::Def(d) => {
                    if i < segs.len() {
                        let df = &self.defs[d];
                        let msg = if df.kind == "enum" {
                            format!("`use {}`: `{}` is a variant of the enum `{}`; `use` imports items of modules, so import the enum (`use {};`) and write `{}::{}`", text, segs[i], df.name, path_text(&segs[..i]), df.name, segs[i])
                        } else {
                            format!("`use {}`: `{}` is {} `{}` and has no item `{}` that `use` can import", text, df.name, if df.kind == "struct" { "a struct" } else { "an item" }, df.name, segs[i])
                        };
                        self.error_at(m, span, msg);
                        return None;
                    }
                    return Some((cur, last_eff, last_kind, last_vis));
                }
                Target::Module(mm) => {
                    if i == segs.len() {
                        return Some((cur, last_eff, last_kind, last_vis));
                    }
                    match self.lookup_entry(mm, &segs[i]) {
                        Some(e) => {
                            let upto = path_text(&segs[..=i]);
                            self.check_access(&e, &segs[i], &upto, m, Site::Use(m, span));
                            cur = e.target;
                            last_eff = e.eff;
                            last_kind = e.kind;
                            last_vis = e.vis;
                            i += 1;
                        }
                        None => {
                            if self.errors.iter().any(|e| e.contains("cycle of imports") && e.contains(&text)) {
                                return None;
                            }
                            let mp = module_text(&self.modules[mm].path);
                            self.error_at(m, span, format!("`use {}`: there is no item or module `{}` in {}", text, segs[i], mp));
                            return None;
                        }
                    }
                }
            }
        }
    }

    fn resolve_all_imports(&mut self) {
        for m in 0..self.modules.len() {
            for idx in 0..self.modules[m].imports.len() {
                let _ = self.resolve_import(m, idx);
            }
        }
    }

    // ---- scopes during the walk

    fn is_generic(&self, n: &str) -> bool {
        self.generics.iter().any(|f| f.contains(n))
    }
    fn is_local(&self, n: &str) -> bool {
        self.locals.iter().any(|f| f.contains(n))
    }
    fn is_nested(&self, n: &str) -> bool {
        self.nested.iter().any(|f| f.contains(n))
    }

    /// Resolves a (possibly multi-segment) name written in the current module. `Some((mangled, consumed))` if
    /// the first `consumed` segments name the item `mangled`; `None` to leave the name as it is.
    /// `value` is true for an expression position.
    fn resolve_segs(&mut self, segs: &[String], value: bool) -> Option<(String, usize, usize)> {
        let first = segs[0].as_str();
        let multi = segs.len() > 1;
        if multi && matches!(first, "self" | "super" | "crate") {
            if first == "self" && !value {
                return None;
            }
            self.error(format!("`{}`: paths start at the package root; there is no `self`, `super` or `crate` (Document 15 §8.4)", path_text(segs)));
            return None;
        }
        if multi && first == "std" {
            self.error(format!("`{}`: the standard library is not yet supported — Phase 16 (Document 15 §8.4)", path_text(segs)));
            return None;
        }
        if self.is_generic(first) || self.is_nested(first) {
            return None;
        }
        if !multi && value && self.is_local(first) {
            return None;
        }
        let from = self.cur_mod;
        let t = match self.lookup_first(from, first, true) {
            Some(t) => t,
            None => {
                if multi && !known::is_known_first_segment(first) && first.chars().next().map_or(false, |c| c.is_lowercase()) {
                    let hint = if self.single { " (a single `.mtn` file has no other files; create a `mountain.toml` to use several)" } else { "" };
                    self.error(format!("unknown module or item `{}` in the path `{}`: paths start at the package root{}", first, path_text(segs), hint));
                }
                return None;
            }
        };
        let mut cur = t;
        let mut i = 1;
        loop {
            match cur {
                Target::Def(d) => {
                    if i < segs.len() {
                        self.check_assoc(d, &segs[i], &path_text(segs));
                    }
                    if !value {
                        self.check_sig(d);
                    }
                    return Some((self.defs[d].mangled.clone(), i, d));
                }
                Target::Module(mm) => {
                    if i == segs.len() {
                        self.error(format!("`{}` is a module, not {}", path_text(segs), if value { "a value" } else { "a type" }));
                        return None;
                    }
                    match self.lookup_entry(mm, &segs[i]) {
                        Some(e) => {
                            let upto = path_text(&segs[..=i]);
                            self.check_access(&e, &segs[i], &upto, from, Site::Body);
                            cur = e.target;
                            i += 1;
                        }
                        None => {
                            let mp = module_text(&self.modules[mm].path);
                            self.error(format!("there is no item or module `{}` in {} (path `{}`)", segs[i], mp, path_text(segs)));
                            return None;
                        }
                    }
                }
            }
        }
    }

    /// `Type::name` where `name` is an inherent method (associated function) of the struct or enum `d`.
    fn check_assoc(&mut self, d: usize, name: &str, path: &str) {
        if !matches!(self.defs[d].kind, "struct" | "enum") {
            return;
        }
        let Some(recs) = self.impl_methods.get(&(d, name.to_string())) else { return };
        let from = self.cur_mod;
        let fpath = self.modules[from].path.clone();
        let mut shown: Option<(usize, Visibility, Span)> = None;
        for rec in recs {
            let opath = &self.modules[rec.module].path;
            if accessible(rec.vis, opath, &fpath) {
                return;
            }
            if shown.is_none() {
                shown = Some((rec.module, rec.vis, rec.span));
            }
        }
        let Some((om, vis, span)) = shown else { return };
        let opath = self.modules[om].path.clone();
        let decl = match self.file_of(om) {
            Some(f) if !self.single => format!(" (declared in {}:{})", f, span),
            _ => String::new(),
        };
        let same = same_package(&opath, &fpath);
        let msg = format!(
            "the method `{}` of `{}` is {}{}, so {} cannot call it (path `{}`); {} (Document 15 §8.5)",
            name,
            self.defs[d].name,
            scope_text(vis, &opath, !same),
            decl,
            module_text(&fpath),
            path,
            advice(vis, same, &format!("fn {}", name))
        );
        self.error(msg);
    }

    /// A type named in a signature that must not expose less visible types (Document 15 §8.5).
    fn check_sig(&mut self, d: usize) {
        let Some(sig) = self.sig.clone() else { return };
        let df = &self.defs[d];
        if df.vis.rank() >= sig.rank {
            return;
        }
        let (tvis, kind, name, module, span) = (df.vis, df.kind, df.name.clone(), df.module, df.span);
        let opath = self.modules[module].path.clone();
        let decl = match self.file_of(module) {
            Some(f) if !self.single => format!(" (declared in {}:{})", f, span),
            _ => String::new(),
        };
        let msg = format!(
            "private type in public signature: {} is `{}` but mentions the {} `{}`, which is only {} to {}{}; make `{}` at least as visible ({}) or make the item that mentions it private (Document 15 §8.5)",
            sig.desc,
            sig.word,
            kind,
            name,
            tvis.written(),
            module_text(&opath),
            decl,
            name,
            advice(tvis, true, &format!("{} {}", keyword_of(kind), name))
        );
        self.error(msg);
    }

    /// Every user-declared type named in `t` (generic parameters and built-in types are not user declarations).
    fn type_defs(&mut self, t: &Type, out: &mut Vec<usize>) {
        let cm = self.cur_mod;
        match t {
            Type::Named(name, args) => {
                if name != "Self" && !self.is_nested(name) {
                    if let Some(d) = self.find_def(cm, name) {
                        out.push(d);
                    }
                }
                for a in args {
                    self.type_defs(a, out);
                }
            }
            Type::Dyn(name, args, _) => {
                if let Some(d) = self.find_def(cm, name) {
                    out.push(d);
                }
                for a in args {
                    self.type_defs(a, out);
                }
            }
            Type::Assoc(b, _) => self.type_defs(b, out),
            Type::Array(i, _) => self.type_defs(i, out),
            Type::Tuple(v) => {
                for x in v {
                    self.type_defs(x, out);
                }
            }
            Type::Ref { inner, .. } | Type::RawPtr { inner, .. } => self.type_defs(inner, out),
            Type::Fn(ps, r) => {
                for p in ps {
                    self.type_defs(p, out);
                }
                self.type_defs(r, out);
            }
            Type::Option(i) => self.type_defs(i, out),
            Type::Result(a, b) => {
                self.type_defs(a, out);
                self.type_defs(b, out);
            }
            _ => {}
        }
    }

    /// "package `x`" (or the root package's name) of the definition `d`.
    fn package_text(&self, d: usize) -> String {
        format!("package `{}`", self.pkgs[self.modules[self.defs[d].module].package].name)
    }

    /// The orphan rule (Document 15 §8.13): `impl Trait for Type` needs the trait or the type (or a type argument
    /// of it) in the current package; an inherent `impl Type` needs the type in the current package. Only user
    /// declarations count; the compiler's built-in traits and types belong to no package.
    fn check_orphan(&mut self, im: &ImplDecl) {
        let cm = self.cur_mod;
        let here = self.modules[cm].package;
        let pkg_of_def = |s: &Self, d: usize| s.modules[s.defs[d].module].package;
        let target_d = self.find_def(cm, &im.target.name);
        match &im.trait_ref {
            None => {
                if let Some(d) = target_d {
                    if pkg_of_def(self, d) != here {
                        let msg = format!(
                            "inherent `impl {}` is in package `{}` but the {} `{}` is declared in {}; an inherent impl is allowed only in the package that declares the type (orphan rule, Document 15 §8.13); define a trait in this package and implement it for the type, or wrap the type in a struct of your own",
                            demangle(&im.target.name), self.pkgs[here].name, self.defs[d].kind, self.defs[d].name, self.package_text(d)
                        );
                        self.error(msg);
                    }
                }
            }
            Some(tr) => {
                let trait_d = self.find_def(cm, &tr.name);
                let mut involved: Vec<usize> = Vec::new();
                if let Some(d) = trait_d {
                    involved.push(d);
                }
                let target_ty = Type::Named(im.target.name.clone(), im.target.args.clone());
                self.type_defs(&target_ty, &mut involved);
                for a in &tr.args {
                    self.type_defs(a, &mut involved);
                }
                if involved.is_empty() {
                    return;
                }
                let local = involved.iter().any(|&d| pkg_of_def(self, d) == here);
                let foreign = involved.iter().any(|&d| pkg_of_def(self, d) != here);
                if local || !foreign {
                    return;
                }
                let tr_text = match trait_d {
                    Some(d) => format!("the trait `{}` of {}", self.defs[d].name, self.package_text(d)),
                    None => format!("the trait `{}` (built in)", demangle(&tr.name)),
                };
                let ty_text = match target_d {
                    Some(d) => format!("the {} `{}` of {}", self.defs[d].kind, self.defs[d].name, self.package_text(d)),
                    None => {
                        let other = involved.iter().find(|&&d| Some(d) != trait_d).copied();
                        match other {
                            Some(d) => format!("the type `{}` (which mentions `{}` of {})", demangle(&im.target.name), self.defs[d].name, self.package_text(d)),
                            None => format!("the type `{}`", demangle(&im.target.name)),
                        }
                    }
                };
                let msg = format!(
                    "the `impl {} for {}` in package `{}` is not allowed: {} and {} are both foreign; one of them must be declared in the package that writes the `impl` (orphan rule, Document 15 §8.13); wrap the type in a struct of this package or define the trait here",
                    demangle(&tr.name), demangle(&im.target.name), self.pkgs[here].name, tr_text, ty_text
                );
                self.error(msg);
            }
        }
    }

    /// The definition `name` (as written in module `m`) stands for, without reporting anything.
    fn find_def(&mut self, m: usize, name: &str) -> Option<usize> {
        let segs: Vec<&str> = name.split("::").collect();
        if self.is_generic(segs[0]) {
            return None;
        }
        let mut cur = self.lookup_first(m, segs[0], true)?;
        for s in &segs[1..] {
            match cur {
                Target::Module(mm) => cur = self.lookup_in_module(mm, s)?,
                Target::Def(_) => return None,
            }
        }
        match cur {
            Target::Def(d) => Some(d),
            Target::Module(_) => None,
        }
    }

    /// Records the inherent methods and trait-provided method names of every `impl` block (before the walk).
    fn index_impls(&mut self) {
        fn impls<'a>(items: &'a [Item], out: &mut Vec<&'a Item>) {
            for it in items {
                match &it.kind {
                    ItemKind::Impl(_) => out.push(it),
                    ItemKind::TargetBlock(_, inner) => impls(inner, out),
                    _ => {}
                }
            }
        }
        let mut mods: Vec<usize> = self.kept.keys().copied().collect();
        mods.sort();
        for m in mods {
            let items = self.kept.remove(&m).unwrap_or_default();
            let mut found = Vec::new();
            impls(&items, &mut found);
            let mut work: Vec<(String, bool, Vec<(String, Visibility)>, Span)> = Vec::new();
            for it in found {
                if let ItemKind::Impl(im) = &it.kind {
                    let fns: Vec<(String, Visibility)> = im.items.iter().filter_map(|ii| if let ImplItem::Fn(f) = ii { Some((f.name.clone(), f.visibility)) } else { None }).collect();
                    work.push((im.target.name.clone(), im.trait_ref.is_some(), fns, it.span));
                }
            }
            for (target, is_trait, fns, span) in work {
                for (name, _) in &fns {
                    self.method_mods.entry(name.clone()).or_default().insert(self.modules[m].path.clone());
                }
                let Some(d) = self.find_def(m, &target) else { continue };
                for (name, vis) in fns {
                    if is_trait {
                        self.trait_provided.entry(d).or_default().insert(name);
                    } else {
                        self.impl_methods.entry((d, name)).or_default().push(MethodRec { module: m, vis, span });
                    }
                }
            }
            self.kept.insert(m, items);
        }
    }

    fn module_arc(&mut self, m: usize) -> std::sync::Arc<Vec<String>> {
        if let Some(a) = self.mod_arcs.get(&m) {
            return a.clone();
        }
        let a = std::sync::Arc::new(self.modules[m].path.clone());
        self.mod_arcs.insert(m, a.clone());
        a
    }

    /// The signature rule for an item of visibility rank `rank` (nothing to check for a private item).
    fn sig_ctx(rank: u8, desc: String) -> Option<SigCtx> {
        if rank == 0 {
            return None;
        }
        Some(SigCtx { rank, desc, word: if rank == 1 { "pub(package)" } else { "pub" } })
    }

    /// Reports `fields` of struct `d` that module `cur_mod` may not use (`what`: "constructed", "destructured").
    fn check_fields(&mut self, d: usize, upto: Option<usize>, what: &str) {
        let df = &self.defs[d];
        let owner = df.module;
        let opath = self.modules[owner].path.clone();
        let from = self.cur_mod;
        let fpath = self.modules[from].path.clone();
        let tuple = df.tuple;
        let bad: Vec<String> = df
            .fields
            .iter()
            .enumerate()
            .filter(|(i, _)| upto.map_or(true, |n| *i < n))
            .filter(|(_, (_, v))| !accessible(*v, &opath, &fpath))
            .map(|(_, (n, _))| if tuple { format!("`.{}`", n) } else { format!("`{}`", n) })
            .collect();
        if bad.is_empty() {
            return;
        }
        let name = df.name.clone();
        let span = df.span;
        let decl = match self.file_of(owner) {
            Some(f) if !self.single => format!(" (declared in {}:{})", f, span),
            _ => String::new(),
        };
        let msg = format!(
            "the {} `{}` has private field(s) {}{}, so it cannot be {} here ({}); add a `pub` constructor function to {} or make the field(s) `pub` / `pub(package)` (Document 15 §8.5)",
            if tuple { "tuple struct" } else { "struct" },
            name,
            bad.join(", "),
            decl,
            what,
            module_text(&fpath),
            module_text(&opath)
        );
        self.error(msg);
    }

    fn resolve_type_name(&mut self, name: &mut String) -> Option<usize> {
        let segs: Vec<String> = name.split("::").map(|s| s.to_string()).collect();
        if let Some((mangled, consumed, d)) = self.resolve_segs(&segs, false) {
            let mut out = mangled;
            for s in &segs[consumed..] {
                out.push_str("::");
                out.push_str(s);
            }
            *name = out;
            return Some(d);
        }
        None
    }

    // ---- walking items

    fn walk_generics(&mut self, g: &mut GenericParams) {
        for p in g.0.iter_mut() {
            match p {
                GenericParam::Type { bounds, .. } => {
                    for b in bounds.iter_mut() {
                        self.walk_bound(b);
                    }
                }
                GenericParam::Const { ty, .. } => self.walk_type(ty),
            }
        }
    }

    fn generic_names(g: &GenericParams) -> HashSet<String> {
        g.0.iter()
            .map(|p| match p {
                GenericParam::Type { name, .. } => name.clone(),
                GenericParam::Const { name, .. } => name.clone(),
            })
            .collect()
    }

    fn walk_bound(&mut self, b: &mut TraitBound) {
        self.resolve_type_name(&mut b.name);
        for a in b.args.iter_mut() {
            self.walk_type(a);
        }
    }

    fn walk_where(&mut self, w: &mut WhereClause) {
        for wb in w.0.iter_mut() {
            if !self.is_generic(&wb.name) {
                self.resolve_type_name(&mut wb.name);
            }
            for b in wb.bounds.iter_mut() {
                self.walk_bound(b);
            }
        }
    }

    fn walk_type(&mut self, t: &mut Type) {
        match t {
            Type::Primitive(_) | Type::Unit | Type::Never => {}
            Type::Named(name, args) => {
                if !self.is_generic(name) && !self.is_nested(name) && name != "Self" {
                    self.resolve_type_name(name);
                }
                for a in args.iter_mut() {
                    self.walk_type(a);
                }
            }
            Type::Assoc(base, _) => self.walk_type(base),
            Type::Array(inner, len) => {
                self.walk_type(inner);
                if let Some(e) = len {
                    self.walk_expr(e);
                }
            }
            Type::Tuple(v) => {
                for x in v.iter_mut() {
                    self.walk_type(x);
                }
            }
            Type::Ref { inner, .. } | Type::RawPtr { inner, .. } => self.walk_type(inner),
            Type::Dyn(name, args, _) => {
                self.resolve_type_name(name);
                for a in args.iter_mut() {
                    self.walk_type(a);
                }
            }
            Type::Fn(ps, r) => {
                for p in ps.iter_mut() {
                    self.walk_type(p);
                }
                self.walk_type(r);
            }
            Type::Option(i) => self.walk_type(i),
            Type::Result(a, b) => {
                self.walk_type(a);
                self.walk_type(b);
            }
            Type::ConstArg(e) => self.walk_expr(e),
        }
    }

    fn walk_type_ref(&mut self, r: &mut TypeRef) {
        if !self.is_generic(&r.name) && !self.is_nested(&r.name) {
            self.resolve_type_name(&mut r.name);
        }
        for a in r.args.iter_mut() {
            self.walk_type(a);
        }
    }

    fn walk_fn(&mut self, f: &mut FnDecl, sig: Option<SigCtx>) {
        let saved = std::mem::replace(&mut self.cur_item, demangle(&f.name));
        self.sig = sig;
        self.generics.push(Self::generic_names(&f.generics));
        self.walk_generics(&mut f.generics);
        self.walk_where(&mut f.where_clause);
        for p in f.params.iter_mut() {
            self.walk_type(&mut p.ty);
            if let Some(d) = &mut p.default {
                self.walk_expr(d);
            }
        }
        if let Some(r) = &mut f.return_type {
            self.walk_type(r);
        }
        self.sig = None;
        let mut frame: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
        frame.insert("self".to_string());
        self.locals.push(frame);
        if let Some(body) = &mut f.body {
            let mut names = HashSet::new();
            collect_nested(body, &mut names);
            self.nested.push(names);
            self.walk_block_noscope(body);
            self.nested.pop();
        }
        self.locals.pop();
        self.generics.pop();
        self.cur_item = saved;
    }

    fn walk_handler(&mut self, h: &mut OnHandler) {
        for p in h.params.iter_mut() {
            self.walk_type(&mut p.ty);
        }
        let mut frame: HashSet<String> = h.params.iter().map(|p| p.name.clone()).collect();
        frame.insert("self".to_string());
        self.locals.push(frame);
        let mut names = HashSet::new();
        collect_nested(&h.body, &mut names);
        self.nested.push(names);
        self.walk_block_noscope(&mut h.body);
        self.nested.pop();
        self.locals.pop();
    }

    fn walk_item(&mut self, item: &mut Item) {
        for a in item.attrs.iter_mut() {
            for e in a.args.iter_mut() {
                self.walk_expr(e);
            }
        }
        let name_for_ctx = kind_of(&item.kind).map(|(_, n)| demangle(n)).unwrap_or_default();
        let ivis = item.visibility;
        item.module = Some(self.module_arc(self.cur_mod));
        let rank = ivis.rank();
        match &mut item.kind {
            ItemKind::Fn(f) => {
                let sig = Self::sig_ctx(rank, format!("the function `{}`", name_for_ctx));
                self.walk_fn(f, sig)
            }
            ItemKind::Struct(s) => {
                self.cur_item = name_for_ctx.clone();
                self.generics.push(Self::generic_names(&s.generics));
                self.sig = Self::sig_ctx(rank, format!("the struct `{}`", name_for_ctx));
                self.walk_generics(&mut s.generics);
                match &mut s.body {
                    StructBody::Named(fs) => {
                        for f in fs.iter_mut() {
                            self.sig = Self::sig_ctx(rank.min(f.visibility.rank()), format!("the field `{}` of the struct `{}`", f.name, name_for_ctx));
                            self.walk_type(&mut f.ty);
                        }
                    }
                    StructBody::Tuple(ts) => {
                        for (i, t) in ts.iter_mut().enumerate() {
                            let fr = s.tuple_vis.get(i).map_or(0, |v| v.rank());
                            self.sig = Self::sig_ctx(rank.min(fr), format!("the field `.{}` of the tuple struct `{}`", i, name_for_ctx));
                            self.walk_type(t);
                        }
                    }
                    StructBody::Unit => {}
                }
                self.sig = None;
                self.generics.pop();
            }
            ItemKind::Enum(e) => {
                self.cur_item = name_for_ctx.clone();
                self.generics.push(Self::generic_names(&e.generics));
                self.sig = Self::sig_ctx(rank, format!("the enum `{}`", name_for_ctx));
                self.walk_generics(&mut e.generics);
                for v in e.variants.iter_mut() {
                    for t in v.data.iter_mut() {
                        self.walk_type(t);
                    }
                }
                self.sig = None;
                self.generics.pop();
            }
            ItemKind::Trait(t) => {
                self.cur_item = name_for_ctx.clone();
                self.generics.push(Self::generic_names(&t.generics));
                self.sig = Self::sig_ctx(rank, format!("the trait `{}`", name_for_ctx));
                self.walk_generics(&mut t.generics);
                self.sig = None;
                for ti in t.items.iter_mut() {
                    if let TraitItem::Fn(f) = ti {
                        let sig = Self::sig_ctx(rank, format!("the method `{}` of the trait `{}`", f.name, name_for_ctx));
                        self.walk_fn(f, sig);
                    }
                }
                self.generics.pop();
            }
            ItemKind::Impl(im) => {
                self.cur_item = "impl".to_string();
                // how visible the impl is: as visible as the narrower of its trait and its type
                let cm = self.cur_mod;
                let target_d = self.find_def(cm, &im.target.name);
                let trait_d = im.trait_ref.as_ref().and_then(|t| self.find_def(cm, &t.name));
                let rank_of = |s: &Self, d: Option<usize>| d.map_or(2, |d| s.defs[d].vis.rank());
                let target_rank = rank_of(self, target_d);
                let impl_rank = if im.trait_ref.is_some() { target_rank.min(rank_of(self, trait_d)) } else { target_rank };
                let target_shown = demangle(&im.target.name);
                self.generics.push(Self::generic_names(&im.generics));
                self.check_orphan(im);
                self.sig = Self::sig_ctx(impl_rank, format!("the `impl` block for `{}`", target_shown));
                self.walk_generics(&mut im.generics);
                if let Some(t) = &mut im.trait_ref {
                    self.walk_type_ref(t);
                }
                self.walk_type_ref(&mut im.target);
                self.walk_where(&mut im.where_clause);
                self.sig = None;
                let is_trait = im.trait_ref.is_some();
                for ii in im.items.iter_mut() {
                    match ii {
                        ImplItem::Fn(f) => {
                            let r = if is_trait { impl_rank } else { impl_rank.min(f.visibility.rank()) };
                            let sig = Self::sig_ctx(r, format!("the method `{}` of `{}`", f.name, target_shown));
                            self.walk_fn(f, sig)
                        }
                        ImplItem::AssocType(_, t) => {
                            self.sig = Self::sig_ctx(impl_rank, format!("the associated type of the `impl` block for `{}`", target_shown));
                            self.walk_type(t);
                            self.sig = None;
                        }
                    }
                }
                self.generics.pop();
            }
            ItemKind::Const(c) => {
                self.cur_item = name_for_ctx.clone();
                self.sig = Self::sig_ctx(rank, format!("the constant `{}`", name_for_ctx));
                self.walk_type(&mut c.ty);
                self.sig = None;
                self.walk_expr(&mut c.value);
            }
            ItemKind::Static(c) => {
                self.cur_item = name_for_ctx.clone();
                self.sig = Self::sig_ctx(rank, format!("the static `{}`", name_for_ctx));
                self.walk_type(&mut c.ty);
                self.sig = None;
                self.walk_expr(&mut c.value);
            }
            ItemKind::TypeAlias(a) => {
                self.cur_item = name_for_ctx.clone();
                self.generics.push(Self::generic_names(&a.generics));
                self.sig = Self::sig_ctx(rank, format!("the type alias `{}`", name_for_ctx));
                self.walk_generics(&mut a.generics);
                self.walk_type(&mut a.ty);
                self.sig = None;
                self.generics.pop();
            }
            ItemKind::Actor(a) => {
                self.cur_item = name_for_ctx;
                for it in a.items.iter_mut() {
                    match it {
                        ActorItem::State(s) => {
                            self.walk_type(&mut s.ty);
                            self.walk_expr(&mut s.value);
                        }
                        ActorItem::On(h) => self.walk_handler(h),
                    }
                }
            }
            ItemKind::Table(t) => {
                self.cur_item = name_for_ctx;
                for f in t.fields.iter_mut() {
                    self.walk_type(&mut f.ty);
                }
            }
            ItemKind::Index(i) => {
                self.resolve_type_name(&mut i.table);
            }
            ItemKind::Ui(u) | ItemKind::Component(u) => {
                self.cur_item = name_for_ctx;
                for it in u.items.iter_mut() {
                    match it {
                        UiItem::State(s) => {
                            self.walk_type(&mut s.ty);
                            self.walk_expr(&mut s.value);
                        }
                        UiItem::Prop(p) => self.walk_type(&mut p.ty),
                        UiItem::Render(b) | UiItem::Mount(b) | UiItem::Unmount(b) => self.walk_block(b),
                        UiItem::Fn(f) => self.walk_fn(f, None),
                    }
                }
            }
            ItemKind::Server(s) => {
                self.cur_item = name_for_ctx;
                for it in s.items.iter_mut() {
                    match it {
                        ServerItem::Listen(args) => {
                            for a in args.iter_mut() {
                                self.walk_expr(&mut a.value);
                            }
                        }
                        ServerItem::On(h) => self.walk_handler(h),
                    }
                }
            }
            ItemKind::Schema(s) => {
                self.cur_item = name_for_ctx;
                for (_, items) in s.versions.iter_mut() {
                    for it in items.iter_mut() {
                        self.walk_item(it);
                    }
                }
            }
            ItemKind::TargetBlock(_, items) => {
                for it in items.iter_mut() {
                    self.walk_item(it);
                }
            }
            ItemKind::Mod(_) | ItemKind::Use(_) | ItemKind::Import(_) => {}
        }
    }

    /// An item written inside a function body: its own name stays (it is local), its references resolve.
    fn walk_nested_item(&mut self, item: &mut Item) {
        match &item.kind {
            ItemKind::Mod(_) | ItemKind::Use(_) | ItemKind::Import(_) => {
                self.error("`mod`, `use` and `import` are not supported inside a function body; write them at the top of a file (Document 15 §8.4)".to_string());
            }
            _ => self.walk_item(item),
        }
    }

    // ---- blocks, statements, patterns

    fn walk_block(&mut self, b: &mut Block) {
        self.locals.push(HashSet::new());
        self.walk_block_noscope(b);
        self.locals.pop();
    }

    fn walk_block_noscope(&mut self, b: &mut Block) {
        for s in b.stmts.iter_mut() {
            match s {
                Stmt::Let { pattern, ty, value, .. } => {
                    if let Some(v) = value {
                        self.walk_expr(v);
                    }
                    if let Some(t) = ty {
                        self.walk_type(t);
                    }
                    let mut binds = Vec::new();
                    self.walk_pattern(pattern, &mut binds);
                    self.bind(binds);
                }
                Stmt::Expr(e) | Stmt::Yield(e) => self.walk_expr(e),
                Stmt::Item(it) => self.walk_nested_item(it),
                Stmt::Return(v) => {
                    if let Some(v) = v {
                        self.walk_expr(v);
                    }
                }
                Stmt::Break { value, .. } => {
                    if let Some(v) = value {
                        self.walk_expr(v);
                    }
                }
                Stmt::Continue { .. } => {}
                Stmt::TargetBlock(_, blk) => self.walk_block(blk),
            }
        }
        if let Some(t) = &mut b.tail {
            self.walk_expr(t);
        }
    }

    fn bind(&mut self, names: Vec<String>) {
        if let Some(f) = self.locals.last_mut() {
            for n in names {
                f.insert(n);
            }
        }
    }

    fn walk_pattern(&mut self, p: &mut Pattern, binds: &mut Vec<String>) {
        match p {
            Pattern::Literal(_) | Pattern::Wildcard => {}
            Pattern::Ident(n) => binds.push(n.clone()),
            Pattern::Mut(n) => binds.push(n.clone()),
            Pattern::TupleStruct(name, subs) => {
                if !self.is_nested(name) {
                    if let Some(d) = self.resolve_type_name(name) {
                        if self.defs[d].kind == "struct" && self.defs[d].tuple && !name.contains("::") {
                            let n = subs.len();
                            self.check_fields(d, Some(n), "destructured");
                        }
                    }
                }
                for s in subs.iter_mut() {
                    self.walk_pattern(s, binds);
                }
            }
            Pattern::Tuple(v) | Pattern::Or(v) => {
                for s in v.iter_mut() {
                    self.walk_pattern(s, binds);
                }
            }
            Pattern::Array(v, rest) => {
                for s in v.iter_mut() {
                    self.walk_pattern(s, binds);
                }
                if let Some(Some(n)) = rest {
                    binds.push(n.clone());
                }
            }
        }
    }

    // ---- expressions

    fn walk_args(&mut self, args: &mut [Arg]) {
        for a in args.iter_mut() {
            self.walk_expr(&mut a.value);
        }
    }

    fn walk_if(&mut self, i: &mut IfExpr) {
        self.walk_expr(&mut i.cond);
        self.walk_block(&mut i.then_block);
        match &mut i.else_branch {
            Some(ElseBranch::If(x)) => self.walk_if(x),
            Some(ElseBranch::Block(b)) => self.walk_block(b),
            None => {}
        }
    }

    fn walk_expr(&mut self, e: &mut Expr) {
        match e {
            Expr::Literal(_) => {}
            Expr::Ident(n) => {
                if !self.is_local(n) && !self.is_generic(n) && !self.is_nested(n) {
                    let name = n.clone();
                    let from = self.cur_mod;
                    match self.lookup_first(from, &name, true) {
                        Some(Target::Def(d)) => {
                            *n = self.defs[d].mangled.clone();
                            if self.defs[d].kind == "struct" && self.defs[d].tuple {
                                self.check_fields(d, None, "constructed");
                            }
                        }
                        Some(Target::Module(_)) => {
                            self.error(format!("`{}` is a module, not a value", name));
                        }
                        None => {}
                    }
                }
            }
            Expr::Path(segs) => {
                if let Some((mangled, consumed, d)) = self.resolve_segs(segs, true) {
                    if consumed == segs.len() && self.defs[d].kind == "struct" && self.defs[d].tuple {
                        self.check_fields(d, None, "constructed");
                    }
                    let mut v = vec![mangled];
                    v.extend(segs[consumed..].iter().cloned());
                    if v.len() == 1 {
                        *e = Expr::Ident(v.pop().unwrap());
                    } else {
                        *segs = v;
                    }
                }
            }
            Expr::TurbofishPath { path, gens } => {
                if let Some((mangled, consumed, d)) = self.resolve_segs(path, true) {
                    if consumed == path.len() && self.defs[d].kind == "struct" && self.defs[d].tuple {
                        self.check_fields(d, None, "constructed");
                    }
                    let mut v = vec![mangled];
                    v.extend(path[consumed..].iter().cloned());
                    let shift = consumed - 1;
                    let mut bad = false;
                    for (idx, _) in gens.iter_mut() {
                        if *idx < shift {
                            bad = true;
                        } else {
                            *idx -= shift;
                        }
                    }
                    if bad {
                        self.error("generic arguments cannot be written on a module name".to_string());
                    }
                    *path = v;
                }
                for (_, args) in gens.iter_mut() {
                    for t in args.iter_mut() {
                        self.walk_type(t);
                    }
                }
            }
            Expr::Paren(x) | Expr::Await(x) | Expr::Propagate(x) | Expr::Throw(x) | Expr::Yield(x) | Expr::Deref(x) | Expr::Volatile(x) | Expr::Spawn(x) => self.walk_expr(x),
            Expr::Borrow { expr, .. } | Expr::Unary { expr, .. } | Expr::Field { expr, .. } => self.walk_expr(expr),
            Expr::Tuple(v) | Expr::Array(v) => {
                for x in v.iter_mut() {
                    self.walk_expr(x);
                }
            }
            Expr::ArrayRepeat(a, b) => {
                self.walk_expr(a);
                self.walk_expr(b);
            }
            Expr::StructLit { name, fields, spread } => {
                if !self.is_nested(name) && !self.is_generic(name) {
                    if let Some(d) = self.resolve_type_name(name) {
                        if self.defs[d].kind == "struct" {
                            self.check_fields(d, None, "constructed");
                        }
                    }
                }
                for (_, x) in fields.iter_mut() {
                    self.walk_expr(x);
                }
                if let Some(s) = spread {
                    self.walk_expr(s);
                }
            }
            Expr::If(i) => self.walk_if(i),
            Expr::Match(m) => {
                self.walk_expr(&mut m.scrutinee);
                for arm in m.arms.iter_mut() {
                    self.locals.push(HashSet::new());
                    let mut binds = Vec::new();
                    for p in arm.patterns.iter_mut() {
                        self.walk_pattern(p, &mut binds);
                    }
                    self.bind(binds);
                    if let Some(g) = &mut arm.guard {
                        self.walk_expr(g);
                    }
                    match &mut arm.body {
                        MatchArmBody::Expr(x) => self.walk_expr(x),
                        MatchArmBody::Block(b) => self.walk_block(b),
                    }
                    self.locals.pop();
                }
            }
            Expr::Loop(l) => match l.as_mut() {
                LoopExpr::Loop { body, .. } => self.walk_block(body),
                LoopExpr::While { cond, body, .. } => {
                    self.walk_expr(cond);
                    self.walk_block(body);
                }
                LoopExpr::For { pattern, iter, body, .. } => {
                    self.walk_expr(iter);
                    self.locals.push(HashSet::new());
                    let mut binds = Vec::new();
                    self.walk_pattern(pattern, &mut binds);
                    self.bind(binds);
                    self.walk_block(body);
                    self.locals.pop();
                }
                LoopExpr::DoWhile { body, cond } => {
                    self.walk_block(body);
                    self.walk_expr(cond);
                }
            },
            Expr::Closure(c) => {
                self.locals.push(HashSet::new());
                for (p, t) in c.params.iter_mut() {
                    if let Some(t) = t {
                        self.walk_type(t);
                    }
                    let mut binds = Vec::new();
                    self.walk_pattern(p, &mut binds);
                    self.bind(binds);
                }
                if let Some(r) = &mut c.return_type {
                    self.walk_type(r);
                }
                match &mut c.body {
                    ClosureBody::Expr(x) => self.walk_expr(x),
                    ClosureBody::Block(b) => self.walk_block(b),
                }
                self.locals.pop();
            }
            Expr::Block(b) | Expr::Unsafe(b) => self.walk_block(b),
            Expr::Binary { lhs, rhs, .. } | Expr::Assign { lhs, rhs, .. } => {
                self.walk_expr(lhs);
                self.walk_expr(rhs);
            }
            Expr::Cast { expr, ty } => {
                self.walk_expr(expr);
                self.walk_type(ty);
            }
            Expr::Range { lo, hi, .. } => {
                self.walk_expr(lo);
                self.walk_expr(hi);
            }
            Expr::Index { expr, index } => {
                self.walk_expr(expr);
                self.walk_expr(index);
            }
            Expr::Call { callee, args } => {
                self.walk_expr(callee);
                self.walk_args(args);
            }
            Expr::MethodCall { receiver, args, gens, .. } => {
                self.walk_expr(receiver);
                self.walk_args(args);
                for t in gens.iter_mut() {
                    self.walk_type(t);
                }
            }
            Expr::Select(arms) => {
                for a in arms.iter_mut() {
                    self.walk_expr(&mut a.channel_expr);
                    self.locals.push(HashSet::new());
                    let mut binds = Vec::new();
                    self.walk_pattern(&mut a.pattern, &mut binds);
                    self.bind(binds);
                    self.walk_expr(&mut a.body);
                    self.locals.pop();
                }
            }
            Expr::Query(q) => {
                self.resolve_type_name(&mut q.table);
            }
            Expr::TryCatch { try_block, catch_var, catch_block } => {
                self.walk_block(try_block);
                self.locals.push(HashSet::new());
                self.bind(vec![catch_var.clone()]);
                self.walk_block(catch_block);
                self.locals.pop();
            }
            Expr::Return(v) => {
                if let Some(v) = v {
                    self.walk_expr(v);
                }
            }
            Expr::Styled { expr, props } => {
                self.walk_expr(expr);
                for (_, x) in props.iter_mut() {
                    self.walk_expr(x);
                }
            }
            Expr::Layout { expr, props, children } => {
                self.walk_expr(expr);
                for (_, x) in props.iter_mut() {
                    self.walk_expr(x);
                }
                for x in children.iter_mut() {
                    self.walk_expr(x);
                }
            }
            Expr::ComponentChildren { name, children } => {
                if !self.is_nested(name) {
                    self.resolve_type_name(name);
                }
                for x in children.iter_mut() {
                    self.walk_expr(x);
                }
            }
            Expr::EventHandler { body, .. } => self.walk_expr(body),
        }
    }
}

/// Names of the items declared anywhere inside a function body (they are local to the function).
fn collect_nested(b: &Block, out: &mut HashSet<String>) {
    fn expr(e: &Expr, out: &mut HashSet<String>) {
        for c in expr_children(e) {
            match c {
                Child::E(x) => expr(x, out),
                Child::B(bb) => collect_nested(bb, out),
            }
        }
    }
    for s in &b.stmts {
        match s {
            Stmt::Item(it) => {
                if let Some((_, n)) = kind_of(&it.kind) {
                    out.insert(n.to_string());
                }
            }
            Stmt::TargetBlock(_, blk) => collect_nested(blk, out),
            _ => {}
        }
    }
    for c in block_children(b) {
        match c {
            Child::E(x) => expr(x, out),
            Child::B(bb) => collect_nested(bb, out),
        }
    }
}

// ------------------------------------------------------------------------------------------------ entry points

/// Resolves one package without dependencies, or a single file (one root module).
pub fn resolve(sources: Vec<ModuleSource>, single_file: bool) -> Result<Resolved, Vec<String>> {
    resolve_packages(vec![PackageUnit { name: String::new(), ident: String::new(), display: String::new(), sources, deps: BTreeMap::new() }], single_file)
}

/// Resolves the package being built (`units[0]`) together with its dependency packages (every other unit),
/// as one module tree and one flat program. Returns every error found, in a deterministic order.
pub fn resolve_packages(units: Vec<PackageUnit>, single_file: bool) -> Result<Resolved, Vec<String>> {
    let mut r = Resolver::new(single_file);
    let mut pending: Vec<(usize, Vec<Item>)> = Vec::new();
    for (k, u) in units.into_iter().enumerate() {
        // the package being built keeps its paths; a dependency lives below the segment `@<ident>`
        let prefix: Vec<String> = if k == 0 { Vec::new() } else { vec![format!("@{}", u.ident)] };
        let mut sources = u.sources;
        sources.sort_by(|a, b| a.path.cmp(&b.path));
        // the root module is the first module of every package
        let root_file = sources.iter().find(|s| s.path.is_empty()).and_then(|s| s.file.clone());
        let root = r.new_module(prefix.clone(), root_file, None, false, Visibility::Pub, k);
        r.pkgs.push(PkgRec { name: u.name, root_module: root, deps: u.deps });
        // all file modules first, so that a root item can be checked against a module of the same name
        for s in sources {
            let mut full = prefix.clone();
            full.extend(s.path.iter().cloned());
            let id = if s.path.is_empty() { root } else { r.ensure_module(&full) };
            if !s.path.is_empty() {
                r.modules[id].file = s.file.clone();
                // reserved names (a file or directory module is normally caught by package loading already)
                let last = s.path[s.path.len() - 1].clone();
                if known::is_compiler_known(&last) || last == "std" {
                    r.cur_span = Span { line: 1, col: 1 };
                    r.error_at(id, Span { line: 1, col: 1 }, format!("reserved name: a module cannot be named `{}` (Document 15 §8.4)", last));
                }
            }
            pending.push((id, s.items));
        }
    }
    for (id, items) in pending {
        let kept = r.collect(id, items);
        r.kept.entry(id).or_default().extend(kept);
    }
    r.check_declarations();
    r.resolve_all_imports();
    r.index_impls();
    // walk every kept item, module by module in path order (root first)
    let order: Vec<usize> = r.by_path.values().copied().collect();
    let mut program = Program { items: Vec::new() };
    for m in order {
        let mut items = r.kept.remove(&m).unwrap_or_default();
        r.cur_mod = m;
        for it in items.iter_mut() {
            r.cur_span = it.span;
            r.cur_item.clear();
            r.generics.clear();
            r.locals.clear();
            r.nested.clear();
            r.walk_item(it);
        }
        program.items.extend(items);
    }
    if !r.errors.is_empty() {
        let mut e = r.errors;
        e.dedup();
        return Err(e);
    }
    let mut files = BTreeMap::new();
    for m in &r.modules {
        let mut mm = m;
        let mut file = mm.file.clone();
        // an inline module reports the file of its enclosing file module
        while mm.inline {
            match mm.parent {
                Some(p) => {
                    mm = &r.modules[p];
                    file = mm.file.clone();
                }
                None => break,
            }
        }
        files.insert(m.path.clone(), file);
    }
    // what the post-type-check visibility pass needs (struct fields and inherent methods)
    let mut members = Members::default();
    for d in 0..r.defs.len() {
        let df = &r.defs[d];
        if df.kind == "struct" {
            members.structs.insert(
                df.mangled.clone(),
                StructInfo {
                    module: r.modules[df.module].path.clone(),
                    package: r.modules[df.module].package,
                    display: df.name.clone(),
                    file: r.file_of(df.module),
                    span: df.span,
                    fields: df.fields.clone(),
                    tuple: df.tuple,
                },
            );
        }
    }
    let mut keys: Vec<&(usize, String)> = r.impl_methods.keys().collect();
    keys.sort();
    for k in keys {
        let df = &r.defs[k.0];
        for rec in &r.impl_methods[k] {
            members.methods.entry((df.mangled.clone(), k.1.clone())).or_default().push(MethodInfo {
                module: r.modules[rec.module].path.clone(),
                package: r.modules[rec.module].package,
                vis: rec.vis,
                display_type: df.name.clone(),
                file: r.file_of(rec.module),
                span: rec.span,
            });
        }
    }
    for (d, names) in &r.trait_provided {
        members.trait_methods.entry(r.defs[*d].mangled.clone()).or_default().extend(names.iter().cloned());
    }
    members.method_modules = r.method_mods.clone();
    members.root_functions = r.modules[0].defs.iter().filter(|(_, d)| r.defs[**d].kind == "function").map(|(n, _)| n.clone()).collect();
    Ok(Resolved { program, info: ResolveInfo { single_file: r.single, files, members, dropped: BTreeMap::new() } })
}

/// Convenience for a loose file: one root module.
pub fn resolve_single(program: Program, file: &str) -> Result<Resolved, Vec<String>> {
    resolve(vec![ModuleSource { path: Vec::new(), file: Some(file.to_string()), items: program.items }], true)
}
