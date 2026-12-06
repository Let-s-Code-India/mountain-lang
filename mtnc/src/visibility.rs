//! Visibility (Document 15 §8.5; Phase 14 M3).
//!
//! Two kinds of checks share the rule `accessible`:
//!
//! * **Name-based** checks (a path or `use` naming an item, a struct literal, a tuple-struct constructor or
//!   pattern, `Type::associated`, a `pub` item's signature, a `pub use` re-export) run inside the resolution
//!   pass (`resolve.rs`), before the type checker, because they need no types.
//! * **Type-based** checks (reading or writing a field `p.x`, calling a method `p.m()`) need the type of the
//!   receiver. They run in `check_members`, immediately after the type checker, on the same program and with the
//!   checker's table of expression types. `mtnc check` and `mtnc build` both go through `driver::check_unit`, so
//!   they agree by construction.
//!
//! The rule (Document 15 §8.5, ruling 2026-12-02): *private* = visible in the declaring module and in all of
//! its descendants in the module tree; `pub(package)` = anywhere in the same package; `pub` = also from other
//! packages. An item carries the id of its package, so M4 (dependencies) only adds a second package id; nothing
//! here assumes there is one.
//!
//! Generated code (desugared actors, generators, drop glue, the prelude, ...) has no module tag
//! (`Item::module` is `None`) or names only generated structs, and is never rejected.

use crate::ast::*;
use crate::desugar::{block_children, expr_children, Child};
use crate::resolve::ResolveInfo;
use crate::token::Span;
use crate::types::{GenericArg, Ty, TypeChecker};
use std::collections::{BTreeMap, BTreeSet};

/// The package a global module path belongs to: dependency packages live below a first segment `@<ident>` (a
/// name no user can write), the package being built has none.
pub fn package_of(path: &[String]) -> Option<&str> {
    path.first().and_then(|s| s.strip_prefix('@'))
}

/// The module path inside its package (the `@ident` segment removed).
pub fn local_path(path: &[String]) -> &[String] {
    if package_of(path).is_some() {
        &path[1..]
    } else {
        path
    }
}

/// `a::b` (the path inside the package; empty for the root module).
pub fn local_text(path: &[String]) -> String {
    local_path(path).join("::")
}

pub fn same_package(a: &[String], b: &[String]) -> bool {
    package_of(a) == package_of(b)
}

/// May code in module `from` use something declared in module `owner` with visibility `vis`? Paths are global
/// (see `package_of`); the package is part of the path, so a second package needs nothing more here.
pub fn accessible(vis: Visibility, owner: &[String], from: &[String]) -> bool {
    match vis {
        Visibility::Pub => true,
        Visibility::PubPackage => same_package(owner, from),
        Visibility::Private => same_package(owner, from) && from.starts_with(owner),
    }
}

/// `module `a::b``, `the root module`, or (a dependency) `module `a::b` of package `x``.
pub fn module_text(path: &[String]) -> String {
    let local = local_path(path);
    match (package_of(path), local.is_empty()) {
        (None, true) => "the root module".to_string(),
        (None, false) => format!("module `{}`", local.join("::")),
        (Some(p), true) => format!("the root module of package `{}`", p),
        (Some(p), false) => format!("module `{}` of package `{}`", local.join("::"), p),
    }
}

/// How a declaration's visibility is worded in a "cannot use" message. Across packages `pub(package)` and
/// private items are both "visible only inside package `x`" (or inside the module).
pub fn scope_text(vis: Visibility, owner: &[String], cross_package: bool) -> String {
    match (vis, package_of(owner)) {
        (Visibility::PubPackage, Some(p)) if cross_package => format!("`pub(package)`, visible only inside package `{}`", p),
        (Visibility::PubPackage, None) if cross_package => "`pub(package)`, visible only inside its own package".to_string(),
        (Visibility::Pub, _) => "pub".to_string(),
        (v, _) => format!("{} to {}", v.written(), module_text(owner)),
    }
}

/// The ways to write a declaration so that a use from `from_pkg` is allowed, as advice for a message.
pub fn advice(vis: Visibility, same_package: bool, written: &str) -> String {
    if vis == Visibility::Private && same_package {
        format!("write `pub(package) {w}` (visible in this package) or `pub {w}` (visible to other packages too)", w = written)
    } else {
        format!("write `pub {}`", written)
    }
}

/// What the type checker's table needs to know about a struct (keyed by its mangled name).
#[derive(Debug, Clone)]
pub struct StructInfo {
    pub module: Vec<String>,
    pub package: usize,
    /// the name as written (demangled)
    pub display: String,
    pub file: Option<String>,
    pub span: Span,
    /// named fields, or `0`, `1`, .. for a tuple struct
    pub fields: Vec<(String, Visibility)>,
    pub tuple: bool,
}

/// An inherent method (keyed by the mangled name of the type and the method name).
#[derive(Debug, Clone)]
pub struct MethodInfo {
    pub module: Vec<String>,
    pub package: usize,
    pub vis: Visibility,
    pub display_type: String,
    pub file: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Default)]
pub struct Members {
    pub structs: BTreeMap<String, StructInfo>,
    pub methods: BTreeMap<(String, String), Vec<MethodInfo>>,
    /// per type: the method names provided by trait impls (a name that is also a trait method is not checked
    /// as an inherent one: the type checker picks, and trait methods are as visible as the trait)
    pub trait_methods: BTreeMap<String, BTreeSet<String>>,
    /// method name -> modules whose `impl` blocks declare a method of that name (inherent or trait impl); lets a
    /// diagnostic that only knows the method name say which file it is in
    pub method_modules: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// names of the functions declared in the root module (they are not mangled, like methods)
    pub root_functions: BTreeSet<String>,
}

// ------------------------------------------------------------------------------------------------ type-based checks

fn base_name(n: &str) -> &str {
    n.split('$').next().unwrap_or(n)
}

/// The nominal type names a receiver of type `t` can be reached through, outermost first (auto-deref through
/// references, `Box`, `Rc`, `Arc`).
fn receiver_names(t: &Ty) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = t.clone();
    loop {
        match cur {
            Ty::Ref(_, inner) => cur = *inner,
            Ty::Named(n) => {
                out.push(base_name(&n).to_string());
                break;
            }
            Ty::Generic(n, args) => {
                out.push(base_name(&n).to_string());
                if matches!(n.as_str(), "Box" | "Rc" | "Arc") {
                    if let Some(GenericArg::Type(inner)) = args.first() {
                        cur = inner.clone();
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }
    out
}

struct MemberCheck<'a> {
    tc: &'a TypeChecker,
    members: &'a Members,
    info: &'a ResolveInfo,
    errors: Vec<String>,
    module: Vec<String>,
    span: Span,
}

impl<'a> MemberCheck<'a> {
    fn where_text(&self) -> String {
        let (file, _) = self.info.locate_module(&self.module);
        if self.info.single_file {
            return format!("{}", self.span);
        }
        match file {
            Some(f) => format!("{}:{} ({})", f, self.span, short_module(&self.module)),
            None => format!("{} ({})", self.span, short_module(&self.module)),
        }
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Field { expr, name } => self.field(expr, name),
            Expr::MethodCall { receiver, name, .. } => self.method(receiver, name),
            _ => {}
        }
        for c in expr_children(e) {
            match c {
                Child::E(x) => self.expr(x),
                Child::B(b) => self.block(b),
            }
        }
    }

    fn block(&mut self, b: &Block) {
        for c in block_children(b) {
            match c {
                Child::E(x) => self.expr(x),
                Child::B(bb) => self.block(bb),
            }
        }
    }

    fn field(&mut self, recv: &Expr, field: &str) {
        let Some(t) = self.tc.type_of(recv) else { return };
        for n in receiver_names(t) {
            let Some(si) = self.members.structs.get(&n) else { continue };
            let Some((_, vis)) = si.fields.iter().find(|(f, _)| f == field) else { return };
            if accessible(*vis, &si.module, &self.module) {
                return;
            }
            let same_pkg = same_package(&si.module, &self.module);
            let decl = match &si.file {
                Some(f) if !self.info.single_file => format!(" (declared in {}:{})", f, si.span),
                _ => String::new(),
            };
            let shown = if si.tuple { format!("field `{}` of the tuple struct `{}`", field, si.display) } else { format!("field `{}` of the struct `{}`", field, si.display) };
            let how = advice(*vis, same_pkg, &if si.tuple { "<type>".to_string() } else { format!("{}: <type>", field) });
            self.errors.push(format!(
                "error: the {} is {}{}, so {} cannot read or write it; {} in the declaration (Document 15 §8.5) --> {}",
                shown,
                scope_text(*vis, &si.module, !same_pkg),
                decl,
                module_text(&self.module),
                how,
                self.where_text()
            ));
            return;
        }
    }

    fn method(&mut self, recv: &Expr, name: &str) {
        let Some(t) = self.tc.type_of(recv) else { return };
        for n in receiver_names(t) {
            // the type checker resolves a call to the inherent method when the type has one of that name (inherent
            // methods come before trait methods), so that is the method whose visibility counts; a call that
            // resolves to a trait method (no inherent one of that name, or through `dyn Trait` / a bound) finds
            // no entry in `members.methods` and is as visible as the trait
            let Some(list) = self.members.methods.get(&(n.clone(), name.to_string())) else { continue };
            // every `impl` block that declares the method must refuse; if one of them allows it, the call is fine
            if list.iter().any(|m| accessible(m.vis, &m.module, &self.module)) {
                return;
            }
            let m = &list[0];
            let decl = match &m.file {
                Some(f) if !self.info.single_file => format!(" (declared in {}:{})", f, m.span),
                _ => String::new(),
            };
            let same_pkg = same_package(&m.module, &self.module);
            let how = advice(m.vis, same_pkg, &format!("fn {}", name));
            self.errors.push(format!(
                "error: the method `{}` of `{}` is {}{}, so {} cannot call it; {} (Document 15 §8.5) --> {}",
                name,
                m.display_type,
                scope_text(m.vis, &m.module, !same_pkg),
                decl,
                module_text(&self.module),
                how,
                self.where_text()
            ));
            return;
        }
    }
}

fn short_module(path: &[String]) -> String {
    let local = local_path(path);
    let base = if local.is_empty() { "root module".to_string() } else { format!("module {}", local.join("::")) };
    base
}

/// Field reads/writes/borrows and method calls of the (already type-checked) program that the visibility rules
/// refuse. Items without a module tag (prelude, generated code) are skipped.
pub fn check_members(program: &Program, tc: &TypeChecker, info: &ResolveInfo) -> Vec<String> {
    let members = &info.members;
    if members.structs.is_empty() && members.methods.is_empty() {
        return Vec::new();
    }
    let mut mc = MemberCheck { tc, members, info, errors: Vec::new(), module: Vec::new(), span: Span { line: 0, col: 0 } };
    for it in crate::desugar::all_items(program) {
        let Some(m) = &it.module else { continue };
        mc.module = (**m).clone();
        mc.span = it.span;
        item_bodies(&mut mc, &it.kind);
    }
    let mut errs = mc.errors;
    errs.dedup();
    errs
}

fn fn_body(mc: &mut MemberCheck, f: &FnDecl) {
    if let Some(b) = &f.body {
        mc.block(b);
    }
}

fn item_bodies(mc: &mut MemberCheck, k: &ItemKind) {
    match k {
        ItemKind::Fn(f) => fn_body(mc, f),
        ItemKind::Impl(im) => {
            for ii in &im.items {
                if let ImplItem::Fn(f) = ii {
                    fn_body(mc, f);
                }
            }
        }
        ItemKind::Trait(t) => {
            for ti in &t.items {
                if let TraitItem::Fn(f) = ti {
                    fn_body(mc, f);
                }
            }
        }
        ItemKind::Const(c) => mc.expr(&c.value),
        ItemKind::Static(c) => mc.expr(&c.value),
        ItemKind::TargetBlock(_, items) => {
            for i in items {
                item_bodies(mc, &i.kind);
            }
        }
        _ => {}
    }
}
