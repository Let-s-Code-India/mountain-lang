//! Core Type System (Phase 3), per Document 25 §2.3's scope: primitive
//! types (Document 5 §2), the full 6-rule type-inference engine
//! (Document 5 §4), and the data-shape half of `struct`/`enum`
//! (Document 7) — fields/variants only, not traits/impl/generics
//! (Phase 4/5).
//!
//! Implementation approach note (flagged, not silently assumed):
//! Document 17 §4.2 describes semantic analysis as "a constraint-based
//! (Hindley-Milner-style) type-inference algorithm". This module
//! implements Document 5 §4's 6 rules directly as a **bidirectional,
//! expected-type-propagating checker** (infer when no expectation is
//! given, check against an expectation when one is) rather than a full
//! generalized HM unifier with a separate constraint-solving pass. This
//! is a deliberate scope decision, not an oversight: Document 5's rules
//! are themselves described operationally (explicit-annotation-wins,
//! literal-defaulting, contextual-adoption, no-cross-branch-guessing,
//! ambiguity-is-an-error) rather than mandating a particular algorithm,
//! and full HM-style unification only becomes necessary once generic
//! type *variables* exist to unify over — which is Phase 5's territory
//! (Document 25 §2.3 explicitly scopes generics/monomorphization there,
//! not here). Revisit this decision in Phase 5 if bidirectional checking
//! turns out to be insufficient once real generic functions need
//! inferring. Flagged for sign-off, consistent with the other flagged
//! deviations from prior phases.
//!
//! Also flagged: `ast::Expr`/`ast::Stmt` don't carry per-node `Span`
//! information yet (only `ast::Item` does, from Phase 2). Type errors
//! below therefore report the *item* they occurred in as context, not a
//! precise line/column — full source-span-per-expression is not
//! required by this phase's exit criteria (Document 25 §2.3 asks for
//! correct accept/reject behavior, not diagnostic precision — that's
//! Document 22/Phase 23's job) but is a real precision gap worth noting
//! rather than silently pretending otherwise.

use crate::ast::*;
type ImpDeclAlias = ImplDecl;
use std::collections::HashMap;

// ---------- Resolved types ----------

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    I8, I16, I32, I64, I128, Isize,
    U8, U16, U32, U64, U128, Usize,
    F32, F64,
    Bool,
    Char,
    StringTy,
    Str,
    Unit,
    Never,
    Array(Box<Ty>),
    /// Phase 11a (Document 5 §3.1): the fixed-size array `[T; N]`, size is part
    /// of the type. Produced only when `N` is an integer literal or a `const`
    /// item; any other size expression (e.g. a const-generic `ROWS * COLS`,
    /// Document 8 §8) still resolves to the unsized `Array` as before.
    Fixed(Box<Ty>, u64),
    /// Phase 11b M4 (Doc 8 §8): `[T; E]` whose length `E` mentions const generic
    /// parameters (`[T; N]`, `[T; ROWS * COLS]`) and so is not a number yet. Becomes a
    /// `Fixed` as soon as the parameters are substituted (monomorphization).
    SymFixed(Box<Ty>, Box<Expr>),
    /// The value bound to a const generic parameter in a substitution (never a real type).
    ConstVal(i64),
    Tuple(Vec<Ty>),
    Ref(bool, Box<Ty>),
    /// Phase 11b M6 (Doc 23 §17.9): a raw pointer `*const T` (false) / `*mut T` (true).
    RawPtr(bool, Box<Ty>),
    /// A user-declared struct or enum with no generic parameters, by
    /// name. Phase 3 had no generics at all; as of Phase 5, a
    /// zero-generic-parameter struct/enum still resolves to this
    /// variant (simplest, most common case), while one with generic
    /// parameters resolves to `Ty::Generic` once concrete/const
    /// arguments are supplied.
    Named(String),
    /// A generic struct/enum instantiated with concrete type and/or
    /// const arguments (Document 8), e.g. `Matrix<f64, 2, 3>` resolves
    /// to `Generic("Matrix", [Type(F64), Const(2), Const(3)])`.
    Generic(String, Vec<GenericArg>),
    /// An unresolved reference to one of the *enclosing* declaration's
    /// own generic type parameters (e.g. `T` inside `struct Pair<A,
    /// B> { first: A, second: B }`'s field types, before any concrete
    /// instantiation is known). Only appears transiently during
    /// generic-declaration registration/substitution; never the final
    /// type of a checked expression in ordinary (non-generic-body)
    /// code.
    TypeParam(String),
    /// `dyn Trait` (Document 7 §4.5) — statically known only to
    /// implement `Trait`, resolved via vtable at runtime. Method
    /// resolution against this type looks up the *trait's* declared
    /// signature, not any concrete `impl`'s.
    /// Fields: trait name, the trait's generic arguments (`dyn Source<i32>`), auto-trait bits (1 = `+ Send`, 2 = `+ Sync`).
    DynTrait(String, Vec<Ty>, u8),
    OptionTy(Box<Ty>),
    ResultTy(Box<Ty>, Box<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    /// Phase 11b-2 (Doc 8 §5): an associated-type projection `Base::Name` that
    /// could not be resolved yet because `Base` is still abstract (`Self` in a
    /// trait declaration, a type parameter `T`). Resolved as soon as `Base`
    /// becomes concrete (see `lookup_assoc`).
    Assoc(Box<Ty>, String),
    /// Phase 11b-2 (Doc 5 §4, rules 3/4/6): an inference variable standing for a type
    /// that a LATER use will fix (`let s = Stack::new(); s.push(1);`). Exists only
    /// inside the checker; every variable is resolved (or reported as ambiguous)
    /// before the program leaves it.
    Infer(u32),
    /// The type of the `null` literal itself (Document 5 §2.6) — only
    /// a valid value inside `unsafe { }` blocks; everywhere else,
    /// wanting "value or absence" must use `OptionTy`.
    Null,
}

/// One generic argument at an instantiation site: either a concrete
/// type (`Matrix<f64, ...>`'s `f64`) or a resolved const value
/// (`Matrix<..., 2, 3>`'s `2`/`3`, Document 8 §8). Phase 5 only
/// supports integer-literal const-generic arguments — Document 8 §8's
/// own examples (`Matrix<f64,2,3>`, array sizes) never show anything
/// else in this position, so nothing broader is invented.
#[derive(Debug, Clone, PartialEq)]
pub enum GenericArg {
    Type(Ty),
    Const(i64),
}

impl std::fmt::Display for GenericArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GenericArg::Type(t) => write!(f, "{}", t),
            GenericArg::Const(n) => write!(f, "{}", n),
        }
    }
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ty::I8 => write!(f, "i8"), Ty::I16 => write!(f, "i16"), Ty::I32 => write!(f, "i32"),
            Ty::I64 => write!(f, "i64"), Ty::I128 => write!(f, "i128"), Ty::Isize => write!(f, "isize"),
            Ty::U8 => write!(f, "u8"), Ty::U16 => write!(f, "u16"), Ty::U32 => write!(f, "u32"),
            Ty::U64 => write!(f, "u64"), Ty::U128 => write!(f, "u128"), Ty::Usize => write!(f, "usize"),
            Ty::F32 => write!(f, "f32"), Ty::F64 => write!(f, "f64"),
            Ty::Bool => write!(f, "bool"), Ty::Char => write!(f, "char"),
            Ty::StringTy => write!(f, "String"), Ty::Str => write!(f, "str"),
            Ty::Unit => write!(f, "()"), Ty::Never => write!(f, "!"),
            Ty::Array(t) => write!(f, "[{}]", t),
            Ty::SymFixed(t, e) => write!(f, "[{}; {}]", t, const_expr_str(e)),
            Ty::RawPtr(m, t) => write!(f, "*{} {}", if *m { "mut" } else { "const" }, t),
            Ty::ConstVal(n) => write!(f, "{}", n),
            Ty::Fixed(t, n) => write!(f, "[{}; {}]", t, n),
            Ty::Tuple(ts) => write!(f, "({})", ts.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ")),
            Ty::Ref(m, t) => write!(f, "&{}{}", if *m { "mut " } else { "" }, t),
            Ty::Named(n) => write!(f, "{}", n),
            Ty::Generic(n, args) => write!(f, "{}<{}>", n, args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")),
            Ty::TypeParam(n) => write!(f, "{}", n),
            Ty::DynTrait(n, a, bits) => {
                write!(f, "dyn {}", n)?;
                if !a.is_empty() {
                    write!(f, "<{}>", a.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "))?;
                }
                if bits & 1 != 0 {
                    write!(f, " + Send")?;
                }
                if bits & 2 != 0 {
                    write!(f, " + Sync")?;
                }
                Ok(())
            }
            Ty::OptionTy(t) => write!(f, "Option<{}>", t),
            Ty::ResultTy(o, e) => write!(f, "Result<{}, {}>", o, e),
            Ty::Fn(ps, r) => write!(f, "fn({}) -> {}", ps.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "), r),
            Ty::Assoc(b, n) => write!(f, "{}::{}", b, n),
            Ty::Infer(i) => write!(f, "?{}", i),
            Ty::Null => write!(f, "null"),
        }
    }
}

/// The single source of truth for `Option`/`Result`'s variants
/// (Document 7 §3.2: both are ordinary two-variant enums). Phase 9:
/// constructor typing (`Ok(..)`/`Err(..)`/`Some(..)`/`None`), pattern
/// binding, and `exhaustive.rs`'s constructor sets ALL read this one
/// table, so the three can never disagree about what an `Option` or
/// `Result` is made of. (Before Phase 9, `exhaustive.rs` carried its own
/// private copy.) Returns `None` for any other type.
pub fn builtin_variants(ty: &Ty) -> std::option::Option<Vec<(&'static str, Vec<Ty>)>> {
    match ty {
        Ty::OptionTy(inner) => Some(vec![
            ("Some", vec![(**inner).clone()]),
            ("None", vec![]),
        ]),
        Ty::ResultTy(ok, err) => Some(vec![
            ("Ok", vec![(**ok).clone()]),
            ("Err", vec![(**err).clone()]),
        ]),
        _ => None,
    }
}

/// Auto-dereferences any number of reference layers (`&T`, `borrow mut
/// T`) so field access, method resolution and indexing work through a
/// `borrow`ed parameter (Document 11 §5's `balance: borrow mut Account`
/// followed by `balance.funds`). Before Phase 9 a `Ty::Ref` receiver
/// silently fell through to `Ty::Unit`.
/// Auto-deref through `Box<T>` (and references to it) for field and method access.
fn peel_box(t: Ty) -> Ty {
    let mut t = strip_refs(t);
    loop {
        match t {
            Ty::Generic(ref n, ref a) if (matches!(n.as_str(), "Box" | "Rc" | "Arc") || crate::locks::is_guard_generic(n)) && !a.is_empty() => match &a[0] {
                GenericArg::Type(inner) => t = strip_refs(inner.clone()),
                _ => return t,
            },
            _ => return t,
        }
    }
}

fn strip_refs(t: Ty) -> Ty {
    match t {
        Ty::Ref(_, inner) => strip_refs(*inner),
        other => other,
    }
}

/// True if a block can never fall off its end normally: no tail
/// expression, and its final statement is `return`/`break`/`continue`,
/// a `throw`, or a call to `panic`. Such a block has type `!`
/// (Document 5 §2.5) rather than `()`, so e.g. a `catch` block ending in
/// `return ...;` (Document 24 §1) unifies with the `try` block's value type.
fn block_diverges(block: &Block) -> bool {
    if block.tail.is_some() {
        return false;
    }
    match block.stmts.last() {
        Some(Stmt::Return(_)) | Some(Stmt::Break { .. }) | Some(Stmt::Continue { .. }) => true,
        Some(Stmt::Expr(e)) => expr_diverges(e),
        _ => false,
    }
}

fn expr_diverges(e: &Expr) -> bool {
    match e {
        Expr::Return(_) | Expr::Throw(_) => true,
        Expr::Call { callee, .. } => matches!(callee.as_ref(), Expr::Ident(n) if n.as_str() == "panic"),
        _ => false,
    }
}

/// The type a CALLER's argument must have for `p` (Phase 11a): a `borrow x: T` /
/// `borrow mut x: T` parameter is passed as the reference `borrow x`, i.e. `&T` /
/// `&mut T` (inside the function the parameter name is used as a plain `T`,
/// Document 6 §3 / Document 10 §2).
fn arg_ty(p: &Param, base: Ty) -> Ty {
    match p.ownership {
        OwnershipMod::Borrow if !p.is_variadic => Ty::Ref(false, Box::new(base)),
        OwnershipMod::BorrowMut if !p.is_variadic => Ty::Ref(true, Box::new(base)),
        _ => base,
    }
}

fn ty_is_integer(t: &Ty) -> bool {
    matches!(t, Ty::I8|Ty::I16|Ty::I32|Ty::I64|Ty::I128|Ty::Isize|Ty::U8|Ty::U16|Ty::U32|Ty::U64|Ty::U128|Ty::Usize)
}
fn ty_is_float(t: &Ty) -> bool {
    matches!(t, Ty::F32 | Ty::F64)
}
fn ty_is_numeric(t: &Ty) -> bool {
    ty_is_integer(t) || ty_is_float(t)
}

/// Resolves an `ast::Type` (syntactic, from the parser) to a `Ty`
/// (semantic). Struct/enum names are trusted to exist here and
/// validated separately by `TypeChecker::check_program`'s name-
/// resolution pass, so an unknown name still produces `Ty::Named`
/// rather than failing here — this function is pure syntax-to-shape
/// translation, not validation.
/// All declared trait bounds of a function's type parameters: inline
/// (`<T: A + B>`) and `where` clauses, merged per parameter (Doc 8 §2/§3).
pub fn fn_bounds(f: &FnDecl) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut add = |p: &str, names: Vec<String>| {
        if let Some(e) = out.iter_mut().find(|(n, _)| n == p) {
            e.1.extend(names);
        } else {
            out.push((p.to_string(), names));
        }
    };
    for g in &f.generics.0 {
        if let GenericParam::Type { name, bounds } = g {
            add(name, bounds.iter().map(|b| b.name.clone()).collect());
        }
    }
    for wb in &f.where_clause.0 {
        add(&wb.name, wb.bounds.iter().map(|b| b.name.clone()).collect());
    }
    out
}

/// Parameterised bounds of `f` (`T: Into<Meters>`): (parameter, trait, resolved arguments).
pub fn fn_bound_args(f: &FnDecl, tparams: &[String]) -> Vec<(String, String, Vec<Ty>)> {
    let mut out = Vec::new();
    let mut add = |p: &str, bs: &[TraitBound]| {
        for b in bs {
            if !b.args.is_empty() {
                out.push((p.to_string(), b.name.clone(), b.args.iter().map(|a| mark_type_params(resolve_type(a), tparams)).collect()));
            }
        }
    };
    for g in &f.generics.0 {
        if let GenericParam::Type { name, bounds } = g {
            add(name, bounds);
        }
    }
    for wb in &f.where_clause.0 {
        add(&wb.name, &wb.bounds);
    }
    out
}

/// The label of an impl of a generic trait, e.g. `From<Feet>` / `Convert<f64>` (shared with codegen).
pub fn trait_label(name: &str, args: &[Ty]) -> String {
    if args.is_empty() {
        name.to_string()
    } else {
        format!("{}<{}>", name, args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "))
    }
}

pub fn resolve_type(t: &Type) -> Ty {
    resolve_type_depth(t, 0)
}

fn ty_has_infer(t: &Ty) -> bool {
    let mut v = Vec::new();
    collect_unbound(t, &mut v);
    !v.is_empty()
}

/// `true` when `t` still mentions a type parameter, an unresolved associated-type projection or
/// an inference variable (so it cannot be compared for equality yet).
fn ty_is_open(t: &Ty) -> bool {
    match t {
        Ty::TypeParam(_) | Ty::Assoc(..) | Ty::Infer(_) => true,
        Ty::Array(i) | Ty::Fixed(i, _) | Ty::SymFixed(i, _) | Ty::Ref(_, i) | Ty::RawPtr(_, i) | Ty::OptionTy(i) => ty_is_open(i),
        Ty::Tuple(v) => v.iter().any(ty_is_open),
        Ty::ResultTy(a, b) => ty_is_open(a) || ty_is_open(b),
        Ty::Fn(ps, r) => ps.iter().any(ty_is_open) || ty_is_open(r),
        Ty::Generic(_, args) => args.iter().any(|a| matches!(a, GenericArg::Type(t) if ty_is_open(t))),
        _ => false,
    }
}

/// The trait declaration spells its own type as `Self` (a `Named("Self")` or marked parameter);
/// replaces it by the implementing type.
fn replace_named_self(t: &Ty, with: &Ty) -> Ty {
    let r = |x: &Ty| Box::new(replace_named_self(x, with));
    match t {
        Ty::Named(n) if n == "Self" => with.clone(),
        Ty::TypeParam(n) if n == "Self" => with.clone(),
        Ty::Array(i) => Ty::Array(r(i)),
        Ty::Fixed(i, n) => Ty::Fixed(r(i), *n),
        Ty::Ref(m, i) => Ty::Ref(*m, r(i)),
        Ty::RawPtr(m, i) => Ty::RawPtr(*m, r(i)),
        Ty::OptionTy(i) => Ty::OptionTy(r(i)),
        Ty::Tuple(v) => Ty::Tuple(v.iter().map(|x| replace_named_self(x, with)).collect()),
        Ty::ResultTy(a, b) => Ty::ResultTy(r(a), r(b)),
        Ty::Fn(ps, ret) => Ty::Fn(ps.iter().map(|x| replace_named_self(x, with)).collect(), r(ret)),
        Ty::Generic(n, args) => Ty::Generic(
            n.clone(),
            args.iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(replace_named_self(t, with)),
                    c => c.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn ty_mentions_var(t: &Ty, id: u32) -> bool {
    let mut v = Vec::new();
    collect_unbound(t, &mut v);
    v.contains(&id)
}

/// Every inference variable id occurring in `t` (callers pass a zonked type, so
/// all of them are unbound).
fn collect_unbound(t: &Ty, out: &mut Vec<u32>) {
    match t {
        Ty::Infer(i) => out.push(*i),
        Ty::Array(i) | Ty::Fixed(i, _) | Ty::SymFixed(i, _) | Ty::Ref(_, i) | Ty::RawPtr(_, i) | Ty::OptionTy(i) | Ty::Assoc(i, _) => collect_unbound(i, out),
        Ty::Tuple(v) => v.iter().for_each(|x| collect_unbound(x, out)),
        Ty::ResultTy(a, b) => {
            collect_unbound(a, out);
            collect_unbound(b, out);
        }
        Ty::Fn(ps, r) => {
            ps.iter().for_each(|x| collect_unbound(x, out));
            collect_unbound(r, out);
        }
        Ty::Generic(_, args) => {
            for a in args {
                if let GenericArg::Type(x) = a {
                    collect_unbound(x, out);
                }
            }
        }
        _ => {}
    }
}

/// One `impl` block that declares associated types (`type Item = i32;`), kept
/// in the per-thread item context so the context-free `resolve_type` /
/// `substitute_type_params` can resolve `Base::Item` projections.
#[derive(Clone)]
struct AssocImpl {
    gnames: Vec<String>,
    target_name: String,
    target_args: Vec<Type>,
    assocs: Vec<(String, Type)>,
}

thread_local! {
    static ASSOC_IMPLS: std::cell::RefCell<Vec<AssocImpl>> = std::cell::RefCell::new(Vec::new());
    static ASSOC_DEPTH: std::cell::Cell<u32> = std::cell::Cell::new(0);
    /// Phase 11b-2: names of user-declared generic structs/enums, so the
    /// context-free `resolve_type` keeps their type arguments (`Ty::Generic`).
    static GENERIC_TYPES: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
    /// Phase 11a: `type Name = ...;` aliases of the program being compiled
    /// (Document 3 Category A `type`: "purely a compile-time naming
    /// convenience"). `resolve_type` is a free function without access to the
    /// checker, so the item context is kept per thread; it is (re)filled by
    /// `register_item_context` at the start of every check/codegen.
    static ALIASES: std::cell::RefCell<HashMap<String, Type>> = std::cell::RefCell::new(HashMap::new());
    /// Phase 11a: integer-valued `const` items, so `[T; N]` with a named
    /// constant `N` resolves to a fixed array.
    static CONSTS: std::cell::RefCell<HashMap<String, i128>> = std::cell::RefCell::new(HashMap::new());
}

/// Integer constant folding for array sizes / `const` items (literals, other
/// consts, parentheses, unary minus, `+ - * / % <<`).
/// True if `e` is built only from integer literals, identifiers, parentheses and
/// `+ - * / % <<` — the shape of a constant length expression (Doc 8 §8's `ROWS * COLS`).
pub fn const_shaped(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Int(_)) | Expr::Literal(Literal::IntHex(_)) | Expr::Literal(Literal::IntOct(_)) | Expr::Literal(Literal::IntBin(_)) => true,
        Expr::Ident(_) => true,
        Expr::Paren(i) => const_shaped(i),
        Expr::Unary { op: UnaryOp::Neg, expr } => const_shaped(expr),
        Expr::Binary { op, lhs, rhs } => matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod | BinaryOp::Shl) && const_shaped(lhs) && const_shaped(rhs),
        _ => false,
    }
}

/// Identifiers occurring in a constant-shaped expression that are not `const` items.
pub fn const_expr_idents(e: &Expr) -> Vec<String> {
    fn go(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::Ident(n) => {
                if !CONSTS.with(|c| c.borrow().contains_key(n)) && !out.contains(n) {
                    out.push(n.clone());
                }
            }
            Expr::Paren(i) | Expr::Unary { expr: i, .. } => go(i, out),
            Expr::Binary { lhs, rhs, .. } => {
                go(lhs, out);
                go(rhs, out);
            }
            _ => {}
        }
    }
    let mut v = Vec::new();
    go(e, &mut v);
    v
}

/// `N` if `e` is exactly the bare identifier `N` (possibly parenthesised).
fn bare_const_param(e: &Expr) -> Option<String> {
    match e {
        Expr::Ident(n) => Some(n.clone()),
        Expr::Paren(i) => bare_const_param(i),
        _ => None,
    }
}

/// If `param` (a declared parameter type) and `arg` (the actual argument type) give a const
/// generic parameter two different values under `subst`, describes the clash.
fn const_conflict(param: &Ty, arg: &Ty, subst: &HashMap<String, Ty>) -> Option<String> {
    match (param, arg) {
        (Ty::Generic(pn, pa), Ty::Generic(an, aa)) if pn == an && pa.len() == aa.len() => {
            for (p, a) in pa.iter().zip(aa.iter()) {
                match (p, a) {
                    (GenericArg::Type(Ty::TypeParam(n)), GenericArg::Const(v)) => {
                        if let Some(Ty::ConstVal(b)) = subst.get(n) {
                            if b != v {
                                return Some(format!("const generic parameter `{}` is {} in one argument but {} in `{}` (`{}` vs `{}`)", n, b, v, arg, param, arg));
                            }
                        }
                    }
                    (GenericArg::Type(p), GenericArg::Type(a)) => {
                        if let Some(m) = const_conflict(p, a, subst) {
                            return Some(m);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        (Ty::SymFixed(p, e), Ty::Fixed(a, m)) => {
            if let Some(x) = const_conflict(p, a, subst) {
                return Some(x);
            }
            let ne = subst_const_expr(e, subst);
            match CONSTS.with(|c| eval_const_int(&ne, &c.borrow())) {
                Some(v) if v != *m as i128 => Some(format!("array length `{}` evaluates to {} but the argument has length {} (`{}` vs `{}`)", const_expr_str(e), v, m, param, arg)),
                _ => None,
            }
        }
        (Ty::Array(p), Ty::Array(a)) | (Ty::Ref(_, p), Ty::Ref(_, a)) | (Ty::OptionTy(p), Ty::OptionTy(a)) | (Ty::Fixed(p, _), Ty::Fixed(a, _)) => const_conflict(p, a, subst),
        (Ty::Tuple(ps), Ty::Tuple(as_)) if ps.len() == as_.len() => ps.iter().zip(as_.iter()).find_map(|(p, a)| const_conflict(p, a, subst)),
        _ => None,
    }
}

/// A written generic argument (turbofish / annotation) as a `Ty`; a constant becomes `ConstVal`.
fn resolve_targ(t: &Type) -> Ty {
    match t {
        Type::ConstArg(e) => match CONSTS.with(|c| eval_const_int(e, &c.borrow())) {
            Some(v) => Ty::ConstVal(v as i64),
            None => resolve_type(t),
        },
        _ => resolve_type(t),
    }
}

/// A generic argument as a `Ty` (a const value becomes `Ty::ConstVal`).
pub fn garg_ty(a: &GenericArg) -> Ty {
    match a {
        GenericArg::Type(t) => t.clone(),
        GenericArg::Const(v) => Ty::ConstVal(*v),
    }
}

/// A resolved `Ty` as a generic argument (`ConstVal` becomes a const argument).
fn ty_garg(t: Ty) -> GenericArg {
    match t {
        Ty::ConstVal(v) => GenericArg::Const(v),
        other => GenericArg::Type(other),
    }
}

/// Parameter name -> argument, over type AND const parameters in declaration order.
fn generic_subst(generics: &[GenericParam], args: &[GenericArg]) -> HashMap<String, Ty> {
    generics.iter().zip(args.iter()).map(|(p, a)| {
        let n = match p { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() };
        (n, garg_ty(a))
    }).collect()
}

/// `e` with every identifier bound to a `Ty::ConstVal` in `subst` replaced by its value.
pub fn subst_const_expr(e: &Expr, subst: &HashMap<String, Ty>) -> Expr {
    match e {
        Expr::Ident(n) => match subst.get(n) {
            Some(Ty::ConstVal(v)) => Expr::Literal(Literal::Int(v.to_string())),
            Some(Ty::Named(m)) => Expr::Ident(m.clone()), // a const parameter of the enclosing generic
            _ => e.clone(),
        },
        Expr::Paren(i) => Expr::Paren(Box::new(subst_const_expr(i, subst))),
        Expr::Unary { op, expr } => Expr::Unary { op: *op, expr: Box::new(subst_const_expr(expr, subst)) },
        Expr::Binary { op, lhs, rhs } => Expr::Binary { op: *op, lhs: Box::new(subst_const_expr(lhs, subst)), rhs: Box::new(subst_const_expr(rhs, subst)) },
        other => other.clone(),
    }
}

pub fn const_expr_str(e: &Expr) -> String {
    match e {
        Expr::Literal(Literal::Int(s)) => s.clone(),
        Expr::Ident(n) => n.clone(),
        Expr::Paren(i) => format!("({})", const_expr_str(i)),
        Expr::Unary { expr, .. } => format!("-{}", const_expr_str(expr)),
        Expr::Binary { op, lhs, rhs } => {
            let o = match op { BinaryOp::Add => "+", BinaryOp::Sub => "-", BinaryOp::Mul => "*", BinaryOp::Div => "/", BinaryOp::Mod => "%", BinaryOp::Shl => "<<", _ => "?" };
            format!("{} {} {}", const_expr_str(lhs), o, const_expr_str(rhs))
        }
        _ => "..".into(),
    }
}

pub fn eval_const_int(e: &Expr, consts: &HashMap<String, i128>) -> Option<i128> {
    match e {
        Expr::Literal(Literal::Int(t)) => t.replace('_', "").parse::<i128>().ok(),
        Expr::Literal(Literal::IntHex(t)) => i128::from_str_radix(t.replace('_', "").trim_start_matches("0x"), 16).ok(),
        Expr::Literal(Literal::IntOct(t)) => i128::from_str_radix(t.replace('_', "").trim_start_matches("0o"), 8).ok(),
        Expr::Literal(Literal::IntBin(t)) => i128::from_str_radix(t.replace('_', "").trim_start_matches("0b"), 2).ok(),
        Expr::Paren(i) => eval_const_int(i, consts),
        Expr::Ident(n) => consts.get(n).copied(),
        Expr::Unary { op: UnaryOp::Neg, expr } => eval_const_int(expr, consts)?.checked_neg(),
        Expr::Binary { op, lhs, rhs } => {
            let (a, b) = (eval_const_int(lhs, consts)?, eval_const_int(rhs, consts)?);
            match op {
                BinaryOp::Add => a.checked_add(b),
                BinaryOp::Sub => a.checked_sub(b),
                BinaryOp::Mul => a.checked_mul(b),
                BinaryOp::Div => a.checked_div(b),
                BinaryOp::Mod => a.checked_rem(b),
                BinaryOp::Shl => u32::try_from(b).ok().and_then(|s| a.checked_shl(s)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Fills the per-thread alias / constant tables from `items` (top-level and
/// hoisted nested items). Idempotent.
pub fn register_item_context(items: &[&Item]) {
    let mut aliases = HashMap::new();
    for it in items {
        if let ItemKind::TypeAlias(a) = &it.kind {
            if a.generics.0.is_empty() {
                aliases.insert(a.name.clone(), a.ty.clone());
            }
        }
    }
    ALIASES.with(|c| *c.borrow_mut() = aliases);
    let mut assoc_impls: Vec<AssocImpl> = Vec::new();
    for it in items {
        if let ItemKind::Impl(i) = &it.kind {
            let assocs: Vec<(String, Type)> = i.items.iter().filter_map(|ii| if let ImplItem::AssocType(n, ty) = ii { Some((n.clone(), ty.clone())) } else { None }).collect();
            if !assocs.is_empty() {
                let gnames = i.generics.0.iter().map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() }).collect();
                assoc_impls.push(AssocImpl { gnames, target_name: i.target.name.clone(), target_args: i.target.args.clone(), assocs });
            }
        }
    }
    ASSOC_IMPLS.with(|c| *c.borrow_mut() = assoc_impls);
    let mut gt = std::collections::HashSet::new();
    for it in items {
        match &it.kind {
            ItemKind::Struct(s) if !s.generics.0.is_empty() => { gt.insert(s.name.clone()); }
            ItemKind::Enum(e) if !e.generics.0.is_empty() => { gt.insert(e.name.clone()); }
            _ => {}
        }
    }
    GENERIC_TYPES.with(|c| *c.borrow_mut() = gt);
    let mut consts: HashMap<String, i128> = HashMap::new();
    for _ in 0..8 {
        for it in items {
            if let ItemKind::Const(c) = &it.kind {
                if !consts.contains_key(&c.name) {
                    if let Some(v) = eval_const_int(&c.value, &consts) {
                        consts.insert(c.name.clone(), v);
                    }
                }
            }
        }
    }
    CONSTS.with(|c| *c.borrow_mut() = consts);
}

/// `Box`/`Rc`/`Arc`/`Weak` are compiler-known generic heap types (Doc 6/13); they need no declaration.
pub fn is_heap_generic(n: &str) -> bool {
    matches!(n, "Box" | "Rc" | "Arc" | "Weak" | "Generator" | "JoinHandle" | "Future" | "ActorRef")
}

/// `Future<T>` (Doc 12 §3, §11.4): the owning handle of a heap-allocated `async fn` frame.
pub fn future_item(t: &Ty) -> Option<Ty> {
    match t {
        Ty::Generic(n, a) if n == "Future" && a.len() == 1 => match &a[0] {
            GenericArg::Type(x) => Some(x.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn future_of(t: Ty) -> Ty {
    Ty::Generic("Future".into(), vec![GenericArg::Type(t)])
}

/// What the type checker knows about one `async fn` for the `Send` analysis of its future
/// (Doc 12 §11.7: a future is `Send` iff everything alive across an `await` is).
#[derive(Default, Clone)]
struct FutInfo {
    not_send: Option<String>,
    deps: Vec<String>,
}

/// `Generator<T>` (Doc 9 §4): the owning handle of a heap-allocated generator frame.
pub fn generator_item(t: &Ty) -> Option<Ty> {
    match t {
        Ty::Generic(n, a) if n == "Generator" && a.len() == 1 => match &a[0] {
            GenericArg::Type(x) => Some(x.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn resolve_type_depth(t: &Type, depth: u32) -> Ty {
    let alias = |name: &str| -> Option<Type> { ALIASES.with(|a| a.borrow().get(name).cloned()) };
    match t {
        Type::Primitive(s) => match s.as_str() {
            "i8" => Ty::I8, "i16" => Ty::I16, "i32" => Ty::I32, "i64" => Ty::I64,
            "i128" => Ty::I128, "isize" => Ty::Isize,
            "u8" => Ty::U8, "u16" => Ty::U16, "u32" => Ty::U32, "u64" => Ty::U64,
            "u128" => Ty::U128, "usize" => Ty::Usize,
            "f32" => Ty::F32, "f64" => Ty::F64,
            "bool" => Ty::Bool, "char" => Ty::Char,
            "String" => Ty::StringTy, "str" => Ty::Str,
            other => match alias(other) {
                Some(a) if depth < 16 => resolve_type_depth(&a, depth + 1),
                _ => Ty::Named(other.to_string()),
            },
        },
        Type::Assoc(base, name) => {
            let b = resolve_type_depth(base, depth);
            lookup_assoc(&b, name).unwrap_or_else(|| Ty::Assoc(Box::new(b), name.clone()))
        }
        Type::Named(n, args) => match alias(n) {
            Some(a) if depth < 16 => resolve_type_depth(&a, depth + 1),
            _ => {
                if !args.is_empty() && (is_heap_generic(n) || n == "Atomic" || crate::locks::is_lock_generic(n) || crate::locks::is_guard_generic(n) || crate::channels::is_chan_generic(n) || GENERIC_TYPES.with(|g| g.borrow().contains(n))) {
                    let mut out = Vec::new();
                    for a in args {
                        match a {
                            // `Box<dyn T>` names the trait object itself (the box is the pointer around it)
                            Type::Dyn(dn, da, bits) if is_heap_generic(n) => out.push(GenericArg::Type(Ty::DynTrait(dn.clone(), da.iter().map(|x| resolve_type_depth(x, depth)).collect(), *bits))),
                            Type::ConstArg(e) => match CONSTS.with(|c| eval_const_int(e, &c.borrow())) {
                                Some(v) => out.push(GenericArg::Const(v as i64)),
                                None => return Ty::Named(n.clone()),
                            },
                            other => out.push(GenericArg::Type(resolve_type_depth(other, depth))),
                        }
                    }
                    if n == "Weak" && out.len() == 2 && matches!(&out[1], GenericArg::Type(Ty::Named(k)) if k == "Rc") {
                        out.truncate(1);
                    }
                    Ty::Generic(n.clone(), out)
                } else {
                    Ty::Named(n.clone())
                }
            }
        },
        Type::Array(inner, size) => {
            let elem = resolve_type_depth(inner, depth);
            if let Some(sz) = size {
                let n = CONSTS.with(|c| eval_const_int(sz, &c.borrow()));
                if let Some(n) = n {
                    if (0..=u32::MAX as i128).contains(&n) {
                        return Ty::Fixed(Box::new(elem), n as u64);
                    }
                } else if const_shaped(sz) && !const_expr_idents(sz).is_empty() {
                    return Ty::SymFixed(Box::new(elem), sz.clone());
                }
            }
            Ty::Array(Box::new(elem))
        }
        Type::Tuple(ts) => Ty::Tuple(ts.iter().map(|x| resolve_type_depth(x, depth)).collect()),
        Type::Ref { mutable, inner, .. } => match &**inner {
            Type::Dyn(dn, da, bits) => Ty::Ref(*mutable, Box::new(Ty::DynTrait(dn.clone(), da.iter().map(|x| resolve_type_depth(x, depth)).collect(), *bits))),
            _ => Ty::Ref(*mutable, Box::new(resolve_type_depth(inner, depth))),
        },
        Type::RawPtr { mutable, inner } => Ty::RawPtr(*mutable, Box::new(resolve_type_depth(inner, depth))),
        // Doc 7 §4.5 / Doc 3 F / Doc 8 §6 (manager decision, Phase 11c): a `dyn Trait` used as a VALUE
        // type (array element, by-value parameter, field, local) is an OWNED trait object = `Box<dyn Trait>`.
        Type::Dyn(n, da, bits) => Ty::Generic("Box".into(), vec![GenericArg::Type(Ty::DynTrait(n.clone(), da.iter().map(|x| resolve_type_depth(x, depth)).collect(), *bits))]),
        Type::Fn(ps, r) => Ty::Fn(ps.iter().map(|x| resolve_type_depth(x, depth)).collect(), Box::new(resolve_type_depth(r, depth))),
        Type::Option(inner) => Ty::OptionTy(Box::new(resolve_type_depth(inner, depth))),
        Type::Result(o, e) => Ty::ResultTy(Box::new(resolve_type_depth(o, depth)), Box::new(resolve_type_depth(e, depth))),
        Type::Unit => Ty::Unit,
        Type::Never => Ty::Never,
        Type::ConstArg(_) => Ty::Unit, // not a real type position; see const_int_value below for the Phase 5 handling
    }
}

/// Extracts an integer value from a const-generic argument expression
/// (Document 8 §8's `Matrix<f64, 2, 3>` — the `2`/`3`). Phase 5 only
/// supports a bare integer literal here (optionally negative, though no
/// spec example shows a negative dimension) — Document 8's own examples
/// never show anything more complex (no const-generic arithmetic
/// expressions like `N + 1`), so nothing broader is invented.
fn const_int_value(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Literal::Int(s)) => s.replace('_', "").parse::<i64>().ok(),
        Expr::Unary { op: UnaryOp::Neg, expr: inner } => {
            const_int_value(inner).map(|n| -n)
        }
        _ => None,
    }
}

/// Resolves the projection `base::name` against the `impl` blocks of the
/// program (Doc 8 §5): the impl whose target matches `base` (after binding the
/// impl's own type parameters) supplies `type name = ...;`. `None` while `base`
/// is still abstract or no impl provides `name`. If two traits implemented for
/// one type both declare an associated type of the same name, the first impl in
/// source order wins (flagged limitation).
pub fn lookup_assoc(base: &Ty, name: &str) -> Option<Ty> {
    let key = ty_lookup_name(base)?;
    if ASSOC_DEPTH.with(|d| d.get()) > 16 {
        return None;
    }
    let entries: Vec<AssocImpl> = ASSOC_IMPLS.with(|c| c.borrow().iter().filter(|e| e.target_name == key).cloned().collect());
    for e in entries {
        let Some((_, rhs)) = e.assocs.iter().find(|(n, _)| n == name) else { continue };
        let targs: Vec<Ty> = e.target_args.iter().map(|a| mark_type_params(resolve_type(a), &e.gnames)).collect();
        let bargs: Vec<Ty> = match base {
            Ty::Generic(_, a) => a.iter().filter_map(|x| if let GenericArg::Type(t) = x { Some(t.clone()) } else { None }).collect(),
            _ => Vec::new(),
        };
        if targs.len() != bargs.len() {
            continue;
        }
        let mut s: HashMap<String, Ty> = HashMap::new();
        for (ta, ba) in targs.iter().zip(bargs.iter()) {
            unify_infer(ta, ba, &mut s);
        }
        if !targs.iter().zip(bargs.iter()).all(|(ta, ba)| substitute_type_params(ta, &s) == *ba) {
            continue; // a specialized impl (`impl C for Stack<i32>`) that does not match
        }
        ASSOC_DEPTH.with(|d| d.set(d.get() + 1));
        let r = substitute_type_params(&mark_type_params(resolve_type(rhs), &e.gnames), &s);
        ASSOC_DEPTH.with(|d| d.set(d.get() - 1));
        return Some(r);
    }
    None
}

/// Replaces `Ty::TypeParam(n)` with the concrete type supplied for `n`
/// in `subst` (used when checking a generic struct literal's fields
/// against a known concrete instantiation, e.g. `Pair<i32, String>`'s
/// `first` field should be checked as `i32`, not the abstract
/// `TypeParam("A")` stored in the struct's registered shape).
pub(crate) fn substitute_type_params(ty: &Ty, subst: &HashMap<String, Ty>) -> Ty {
    match ty {
        Ty::TypeParam(n) => subst.get(n).cloned().unwrap_or_else(|| ty.clone()),
        Ty::Assoc(b, n) => {
            let nb = substitute_type_params(b, subst);
            lookup_assoc(&nb, n).unwrap_or_else(|| Ty::Assoc(Box::new(nb), n.clone()))
        }
        Ty::Generic(n, args) => Ty::Generic(n.clone(), args.iter().map(|a| match a {
            GenericArg::Type(t) => match substitute_type_params(t, subst) {
                Ty::ConstVal(v) => GenericArg::Const(v),
                other => GenericArg::Type(other),
            },
            c => c.clone(),
        }).collect()),
        Ty::Array(inner) => Ty::Array(Box::new(substitute_type_params(inner, subst))),
        Ty::Fixed(inner, n) => Ty::Fixed(Box::new(substitute_type_params(inner, subst)), *n),
        Ty::SymFixed(inner, e) => {
            let ne = subst_const_expr(e, subst);
            let ni = substitute_type_params(inner, subst);
            match CONSTS.with(|c| eval_const_int(&ne, &c.borrow())) {
                Some(n) if (0..=u32::MAX as i128).contains(&n) => Ty::Fixed(Box::new(ni), n as u64),
                _ => Ty::SymFixed(Box::new(ni), Box::new(ne)),
            }
        }
        Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| substitute_type_params(t, subst)).collect()),
        Ty::Ref(m, inner) => Ty::Ref(*m, Box::new(substitute_type_params(inner, subst))),
        Ty::RawPtr(m, inner) => Ty::RawPtr(*m, Box::new(substitute_type_params(inner, subst))),
        Ty::OptionTy(inner) => Ty::OptionTy(Box::new(substitute_type_params(inner, subst))),
        Ty::ResultTy(o, e) => Ty::ResultTy(
            Box::new(substitute_type_params(o, subst)),
            Box::new(substitute_type_params(e, subst)),
        ),
        Ty::Fn(ps, r) => Ty::Fn(
            ps.iter().map(|t| substitute_type_params(t, subst)).collect(),
            Box::new(substitute_type_params(r, subst)),
        ),
        other => other.clone(),
    }
}

/// Structural unification for generic-parameter inference (Document 8
/// §2's own example: `fn largest<T>(list: [T]) -> T`, called as
/// `largest(nums)` where `nums: [i32]`, must infer `T = i32`). Walks
/// `param_ty` (which may contain `Ty::TypeParam` placeholders, from a
/// generic function's registered signature) against `arg_ty` (the
/// actual, concrete argument type), binding each `TypeParam` name to
/// whatever concrete type structurally occupies that position. Only
/// handles the structural shapes Document 8's own examples actually
/// use (a bare type parameter, one level of `[T]`/`&T`/tuple nesting) —
/// deeper or more exotic unification isn't attempted; an unresolved
/// type parameter is simply left unbound rather than reported as an
/// error (a known, flagged scope simplification).
fn unify_infer(param_ty: &Ty, arg_ty: &Ty, out: &mut HashMap<String, Ty>) {
    match (param_ty, arg_ty) {
        (Ty::TypeParam(n), t) => {
            out.entry(n.clone()).or_insert_with(|| t.clone());
        }
        (Ty::Generic(pn, pa), Ty::Generic(an, aa)) if pn == an && pa.len() == aa.len() => {
            for (p, a) in pa.iter().zip(aa.iter()) {
                match (p, a) {
                    (GenericArg::Type(p), GenericArg::Type(a)) => unify_infer(p, a, out),
                    // a const parameter (`R` in `Matrix<f64, R, K>`) meets a value
                    (GenericArg::Type(p), GenericArg::Const(v)) => unify_infer(p, &Ty::ConstVal(*v), out),
                    _ => {}
                }
            }
        }
        (Ty::SymFixed(p, e), Ty::Fixed(a, n)) => {
            unify_infer(p, a, out);
            if let Some(name) = bare_const_param(e) {
                out.entry(name).or_insert(Ty::ConstVal(*n as i64));
            }
        }
        (Ty::SymFixed(p, e1), Ty::SymFixed(a, e2)) => {
            unify_infer(p, a, out);
            // inside a generic body the "value" of the caller's own const parameter is its name
            if let (Some(n1), Some(n2)) = (bare_const_param(e1), bare_const_param(e2)) {
                out.entry(n1).or_insert(Ty::Named(n2));
            }
        }
        (Ty::SymFixed(p, _), Ty::Array(a)) => unify_infer(p, a, out),
        (Ty::Array(p), Ty::Array(a)) => unify_infer(p, a, out),
        (Ty::Array(p), Ty::Fixed(a, _)) | (Ty::Fixed(p, _), Ty::Fixed(a, _)) | (Ty::Fixed(p, _), Ty::Array(a)) => unify_infer(p, a, out),
        (Ty::Ref(_, p), Ty::Ref(_, a)) | (Ty::RawPtr(_, p), Ty::RawPtr(_, a)) => unify_infer(p, a, out),
        (Ty::Tuple(ps), Ty::Tuple(as_)) if ps.len() == as_.len() => {
            for (p, a) in ps.iter().zip(as_.iter()) {
                unify_infer(p, a, out);
            }
        }
        _ => {}
    }
}

/// Canonical registry-lookup key for a `Ty` — the same key `impls_by_type`
/// is keyed by (an `impl`'s `target.name`, which for a primitive like
/// `impl Comparable for i32` is literally the text `"i32"`, since
/// primitive type names lex as plain identifiers, not keywords — Phase
/// 1's design decision). Used by `satisfies_bound` so a trait bound can
/// be checked against a monomorphized primitive type just as well as a
/// user-declared struct/enum.
fn ty_lookup_name(ty: &Ty) -> Option<String> {
    match ty {
        Ty::Named(n) | Ty::Generic(n, _) => Some(n.clone()),
        Ty::I8 => Some("i8".into()), Ty::I16 => Some("i16".into()), Ty::I32 => Some("i32".into()),
        Ty::I64 => Some("i64".into()), Ty::I128 => Some("i128".into()), Ty::Isize => Some("isize".into()),
        Ty::U8 => Some("u8".into()), Ty::U16 => Some("u16".into()), Ty::U32 => Some("u32".into()),
        Ty::U64 => Some("u64".into()), Ty::U128 => Some("u128".into()), Ty::Usize => Some("usize".into()),
        Ty::F32 => Some("f32".into()), Ty::F64 => Some("f64".into()),
        Ty::Bool => Some("bool".into()), Ty::Char => Some("char".into()),
        Ty::StringTy => Some("String".into()), Ty::Str => Some("str".into()),
        _ => None,
    }
}

// ---------- Errors ----------

#[derive(Debug, Clone, PartialEq)]
pub struct TypeError {
    pub message: String,
    /// Best-available context: which item this occurred in. See the
    /// module doc comment's note on why this isn't a precise span yet.
    pub context: String,
}

impl std::fmt::Display for TypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "type error in `{}`: {}", self.context, self.message)
    }
}

// ---------- Struct/enum data-shape registry ----------

#[derive(Debug, Clone)]
pub struct StructShape {
    pub fields: Vec<(String, Ty)>,
    /// `true` for `struct Foo(A, B);` tuple structs — fields are
    /// positionally named "0", "1", ... internally.
    pub is_tuple: bool,
    /// This struct's own generic parameters, in declaration order
    /// (Document 8 §1/§8) — empty for a non-generic struct. Field types
    /// referencing one of these by name are stored as `Ty::TypeParam`,
    /// not `Ty::Named` (see `mark_type_params`).
    pub generics: Vec<GenericParam>,
}

/// Recursively replaces `Ty::Named(n)` with `Ty::TypeParam(n)` wherever
/// `n` matches one of the enclosing declaration's own generic
/// parameter names — so a generic struct's field types (e.g. `struct
/// Pair<A, B> { first: A, second: B }`) correctly distinguish "this
/// field's type is the generic parameter A" from "this field's type is
/// a concrete struct that happens to be named A". Applied once, right
/// after a generic struct/enum's fields are resolved via the ordinary
/// (context-free) `resolve_type`.
pub(crate) fn mark_type_params(ty: Ty, param_names: &[String]) -> Ty {
    match ty {
        Ty::Named(n) if param_names.contains(&n) => Ty::TypeParam(n),
        Ty::Assoc(b, n) => Ty::Assoc(Box::new(mark_type_params(*b, param_names)), n),
        Ty::Generic(n, args) => Ty::Generic(n, args.into_iter().map(|a| match a {
            GenericArg::Type(t) => GenericArg::Type(mark_type_params(t, param_names)),
            c => c,
        }).collect()),
        Ty::Array(inner) => Ty::Array(Box::new(mark_type_params(*inner, param_names))),
        Ty::Fixed(inner, n) => Ty::Fixed(Box::new(mark_type_params(*inner, param_names)), n),
        Ty::SymFixed(inner, e) => Ty::SymFixed(Box::new(mark_type_params(*inner, param_names)), e),
        Ty::Tuple(ts) => Ty::Tuple(ts.into_iter().map(|t| mark_type_params(t, param_names)).collect()),
        Ty::Ref(m, inner) => Ty::Ref(m, Box::new(mark_type_params(*inner, param_names))),
        Ty::RawPtr(m, inner) => Ty::RawPtr(m, Box::new(mark_type_params(*inner, param_names))),
        Ty::OptionTy(inner) => Ty::OptionTy(Box::new(mark_type_params(*inner, param_names))),
        Ty::ResultTy(o, e) => Ty::ResultTy(
            Box::new(mark_type_params(*o, param_names)),
            Box::new(mark_type_params(*e, param_names)),
        ),
        Ty::Fn(ps, r) => Ty::Fn(
            ps.into_iter().map(|t| mark_type_params(t, param_names)).collect(),
            Box::new(mark_type_params(*r, param_names)),
        ),
        other => other,
    }
}

#[derive(Debug, Clone)]
pub struct EnumShape {
    pub variants: Vec<(String, Vec<Ty>)>,
    pub generics: Vec<GenericParam>,
}

/// A method signature (params excluding `self`, return type). Used for
/// both trait-declared methods and concrete `impl`-provided methods.
#[derive(Debug, Clone)]
pub struct FnSig {
    pub params: Vec<Ty>,
    pub ret: Ty,
    /// `true` if this is a trait method with a default body (Document 7
    /// §4.3) — such methods are *not* required to be re-implemented by
    /// an `impl`. Always `true` (irrelevant) for `ImplRecord` methods,
    /// which always have a body by construction.
    pub has_default_body: bool,
    /// Phase 11c C1: the method's OWN type parameters (`fn pick<U>(..)`), marked
    /// with `TypeParam` inside `params`/`ret`; empty for ordinary methods.
    pub own: Vec<String>,
    pub own_bounds: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone)]
pub struct TraitShape {
    pub methods: HashMap<String, FnSig>,
    /// Names of the associated types declared by the trait (`type Item;`, Doc 8 §5).
    pub assoc_types: Vec<String>,
    /// Type parameters of a generic trait (`trait Convert<T>`); signatures mention them as `TypeParam`.
    pub generics: Vec<String>,
}

/// One `impl` block's provided methods for a given target type. `Vec`
/// (not a single record) because a type can have both an inherent impl
/// and multiple trait impls, all contributing callable methods.
#[derive(Debug, Clone)]
pub struct ImplRecord {
    pub trait_name: Option<String>,
    /// The trait reference's own generic arguments, resolved (Phase 9):
    /// `impl From<IoError> for AppError` records `[IoError]` here. Needed
    /// so the `?` operator's `.into()` step (Document 11 §2) can ask "does
    /// `From<E2> for E` exist" -- `trait_name` alone can't distinguish
    /// `From<IoError>` from `From<ParseError>` on the same target type.
    pub trait_args: Vec<Ty>,
    pub methods: HashMap<String, FnSig>,
}

/// A method of a generic `impl<..> Type<..>` block (Phase 11b-2): types are
/// "marked" (`Ty::TypeParam`) in terms of the impl's own generic parameters.
#[derive(Debug, Clone)]
pub struct GMethod {
    pub params: Vec<Ty>,
    pub ret: Ty,
    /// the method's own type parameters (Phase 11c C1), marked in `params`/`ret`
    pub own: Vec<String>,
    pub own_bounds: Vec<(String, Vec<String>)>,
}

fn generic_names(g: &GenericParams) -> Vec<String> {
    g.0.iter().map(|g| match g {
        GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone(),
    }).collect()
}

/// A generic `impl` block. Its bodies are checked only after
/// monomorphization (on the concrete copies); here only signatures are kept
/// so calls and method calls on `Type<Args>` can be typed and inferred.
#[derive(Debug, Clone)]
pub struct GenericImpl {
    pub generics: Vec<String>,
    pub target_args: Vec<Ty>,
    pub trait_name: Option<String>,
    /// Arguments of a generic trait (`impl<T> Source<T> for Holder<T>`), marked with `TypeParam`.
    pub trait_args: Vec<Ty>,
    pub methods: HashMap<String, GMethod>,
}

pub struct TypeChecker {
    /// Phase 11b M6: how many `unsafe { }` blocks lexically enclose the expression being checked.
    unsafe_depth: u32,
    structs: HashMap<String, StructShape>,
    enums: HashMap<String, EnumShape>,
    /// Registered `fn` signatures (Document 5 §5: params/return type
    /// are always explicit, so these are always fully known) — enables
    /// Document 5 rule 3 (contextual inference) to work through real
    /// function calls, e.g. `fn setAge(age: u8) {...} setAge(25);`
    /// (Document 5 §4's own example) correctly infers `25: u8`.
    /// Extended in Phase 5 to also carry generic parameters and
    /// where-clause bounds (Document 8 §2/§3), so a call to a generic
    /// function can infer its type parameters from argument types and
    /// verify the declared bounds are actually satisfied.
    functions: HashMap<String, FunctionShape>,
    traits: HashMap<String, TraitShape>,
    impls_by_type: HashMap<String, Vec<ImplRecord>>,
    /// (impl target, method) pairs declared `borrow mut self`: a read guard / `Rc` / `Arc` cannot call them.
    mut_self_methods: std::collections::HashSet<(String, String)>,
    /// Phase 11a: `const`/`static` items (name -> declared type); an identifier
    /// that is not a local resolves here.
    globals: HashMap<String, Ty>,
    /// Phase 11a: the concrete type of the `impl` whose method is being checked
    /// (what `Self` means in expressions: `Self { .. }`, `Self::new()`).
    self_type: Option<Ty>,
    /// Stack of currently-enclosing loops (Phase 8, Document 9 §3.5),
    /// innermost last. Replaces an earlier draft that walked each
    /// `loop`'s body twice (once to collect `break <value>;` types,
    /// once normally) -- which would have reported any real type error
    /// inside a break-value expression twice over. This single-pass
    /// design has `check_stmt`'s `Break` handling record a break's
    /// checked value type directly into its target frame as it's
    /// encountered during the ONE normal walk, via `find_loop_frame`.
    loop_frames: Vec<LoopFrame>,
    /// Phase 9: stack of propagation targets (see `PropTarget`).
    prop_targets: Vec<PropTarget>,
    /// Phase 12 M1: for each closure whose return type is not known up front, the type of its first `return <value>`.
    closure_ret_seen: Vec<Option<Ty>>,
    /// The item type of the generator function being checked (Phase 12 M2).
    cur_gen: Option<Ty>,
    /// Phase 12 M4: may `await` appear here (the body of an `async fn`, not inside a closure)?
    await_ok: bool,
    /// the message for an `await` where it may not appear
    await_why: String,
    /// key of the `async fn` being checked (`name` or `Type::name`)
    cur_async_fn: Option<String>,
    /// per `async fn` key: what is held across its `await`s
    future_info: HashMap<String, FutInfo>,
    /// keys of every `async fn`
    async_fns: std::collections::HashSet<String>,
    /// `spawn <call of an async fn>` sites: (key, context), resolved after all bodies are checked
    future_spawns: Vec<(String, String)>,
    /// Receivers of `JoinHandle::join` (it consumes the handle; Phase 12 M3).
    join_receivers: std::collections::HashSet<usize>,
    /// addresses of `send` / `recv` calls on channel handles (they are awaitable in async code)
    chan_ops: std::collections::HashSet<usize>,
    /// the channel call that is the operand of the `await` being checked
    awaited_chan: Option<usize>,
    /// For each `select` arm (keyed by its receiver expression): whether the `Option<T>` it binds is `Copy` (Phase 13 M4).
    select_copy: HashMap<usize, bool>,
    /// Calls that return a lock guard (`lock`, `tryRead`, ..): the borrow checker ties the guard to its lock.
    guard_exprs: std::collections::HashSet<usize>,
    /// Phase 9: set whenever a call/method/path/field/await fell back to
    /// the "unresolved, stay silent" result. `check_propagate` consults
    /// it to tell "`?` applied to an unresolvable stdlib call" (silent)
    /// from "`?` applied to something genuinely not a Result/Option"
    /// (a real error).
    saw_unresolved: bool,
    /// Phase 9: every resolved propagation edge, in source order.
    pub propagations: Vec<PropagationRecord>,
    /// Phase 10 (Document 17 §1 "TYPED AST"): the resolved type of every
    /// expression the checker visited, keyed by the expression node's
    /// address (`&Expr as *const Expr as usize`). The AST is never
    /// mutated or moved after parsing, so node addresses are stable
    /// identities; this is the smallest mechanism that gives codegen a
    /// typed view without adding a type slot/id to every `Expr`. Look up
    /// with `TypeChecker::type_of`.
    pub expr_types: HashMap<usize, Ty>,
    /// Phase 10: for every `try`/`catch` expression (keyed like
    /// `expr_types`), the resolved `(value type, error type)` of Document
    /// 11 §3's implicit wrapper `Result<value, error>`; consumed by the
    /// `desugar` pass.
    pub try_info: HashMap<usize, (Ty, Ty)>,
    pub errors: Vec<TypeError>,
    /// Phase 11b-2: generic-call instantiations, keyed by the callee
    /// expression's identity: (generic fn name, concrete type arguments in
    /// declaration order). Consumed by `mono`.
    pub instances: HashMap<usize, (String, Vec<Ty>)>,
    /// Phase 11c C1: method call address -> (receiver type name, method, its own type arguments)
    pub method_instances: HashMap<usize, (String, String, Vec<Ty>)>,
    /// set by the driver for the check after `strip_generics`: generic method templates are gone then
    pub final_pass: bool,
    /// set for `--target wasm`: `thread::spawnOS` is a compile error (Document 21 §9.9 rule 5)
    pub no_os_threads: bool,
    /// `match` expressions (by address) whose scrutinee lives behind a reference: owning bindings are `&T`.
    pub match_by_ref: std::collections::HashSet<usize>,
    /// Expressions (by address) coerced to a trait object: (source type, target type). Phase 11c C5.
    pub dyn_coercions: HashMap<usize, (Ty, Ty)>,
    self_borrowed: bool,
    /// Type/const parameter names of the function currently being checked.
    cur_tparams: Vec<String>,
    /// Const generic parameter names of the function being checked (usable as `usize` values
    /// and in array lengths; their value is only known after monomorphization).
    cur_const_params: Vec<String>,
    /// Arguments of the parameterised bounds of the function being checked (`S: Source<i32>`).
    cur_bound_args: Vec<(String, String, Vec<Ty>)>,
    /// Phase 11b M5: which impl of a generic trait a method / associated-function call resolved
    /// to (call expression address -> `Trait<Args>`); consumed by codegen.
    pub impl_choice: HashMap<usize, String>,
    /// `.into()` calls (call address -> target type name; `None` = identity), rewritten by `mono`.
    pub into_calls: HashMap<usize, Option<String>>,
    /// Structs marked `@copy` (Doc 23 §17.8): the element types `[x; N]` accepts.
    copy_structs: std::collections::HashSet<String>,
    /// Declared bounds of the function being checked (for T-typed arguments).
    cur_bounds: Vec<(String, Vec<String>)>,
    generic_impls: HashMap<String, Vec<GenericImpl>>,
    /// Inference variables (index = id) and, per variable, the error to report if it
    /// is never fixed: (message, context).
    infer: Vec<Option<Ty>>,
    infer_info: Vec<(String, String)>,
    /// Bound checks of generic calls whose type argument was not known yet.
    pending_bounds: Vec<(Ty, String, String, String, String)>,
    /// Callee expression identity -> the concrete generic type an associated
    /// call `Type::f(..)` / `Type::<A>::f(..)` was resolved against.
    pub type_paths: HashMap<usize, Ty>,
    /// Expression identity -> name of the monomorphized instance (`Holder$i32`) a literal /
    /// variant / associated call was resolved against, when the expected type already
    /// named the instance (checking an instantiated copy). Consumed by `mono`.
    pub inst_names: HashMap<usize, String>,
}

#[derive(Debug, Clone)]
pub struct FunctionShape {
    pub params: Vec<Ty>,
    pub ret: Ty,
    pub generics: Vec<GenericParam>,
    /// Flattened from `ast::WhereClause`: type-param name -> the list of
    /// trait names it must satisfy (Document 8 §3's `T: A + B` becomes
    /// `["A", "B"]`). Trait-bound generic *arguments* (e.g. a bound
    /// written `T: Container<i32>`) aren't tracked — Document 8's own
    /// examples (`T: Comparable`, `T: Serializable + Comparable + Clone`)
    /// never show a parameterized bound, so nothing broader is invented.
    pub bounds: Vec<(String, Vec<String>)>,
    /// Phase 11b M5: the generic ARGUMENTS of parameterised bounds (`T: Into<Meters>`,
    /// `T: Convert<f64>`): (type parameter, trait, arguments marked with `TypeParam`).
    pub bound_args: Vec<(String, String, Vec<Ty>)>,
}

/// Local variable environment: a stack of scopes (blocks introduce a
/// new scope; `let` bindings add to the innermost one).
///
/// Phase 11c (C1): every binding is IMMUTABLE unless marked (`let mut`,
/// `mut` in a pattern, a `borrow mut` parameter), Document 3 `let`/`mut`.
/// A `let x: T;` without initialiser is a *deferred* binding: its first
/// assignment (on a path, at the same loop depth) is the initialisation.
#[derive(Clone)]
struct Env {
    scopes: Vec<HashMap<String, Ty>>,
    /// per scope, the names declared mutable
    muts: Vec<std::collections::HashSet<String>>,
    /// per scope, deferred-initialisation bindings: name -> (loop depth at declaration, maybe-assigned)
    deferred: Vec<HashMap<String, (usize, bool)>>,
    /// loops and closure bodies entered since the function started
    loop_depth: usize,
}
fn arms_merged_or(into: &mut DeferredState, other: &DeferredState) {
    if into.len() != other.len() {
        return;
    }
    for (mine, theirs) in into.iter_mut().zip(other.iter()) {
        for (k, (_, a)) in theirs {
            if *a {
                if let Some(e) = mine.get_mut(k) {
                    e.1 = true;
                }
            }
        }
    }
}
type DeferredState = Vec<HashMap<String, (usize, bool)>>;
impl Env {
    fn new() -> Self {
        Env { scopes: vec![HashMap::new()], muts: vec![Default::default()], deferred: vec![Default::default()], loop_depth: 0 }
    }
    fn push(&mut self) {
        self.scopes.push(HashMap::new());
        self.muts.push(Default::default());
        self.deferred.push(Default::default());
    }
    fn pop(&mut self) {
        self.scopes.pop();
        self.muts.pop();
        self.deferred.pop();
    }
    fn insert(&mut self, name: String, ty: Ty) {
        self.muts.last_mut().unwrap().remove(&name);
        self.deferred.last_mut().unwrap().remove(&name);
        self.scopes.last_mut().unwrap().insert(name, ty);
    }
    fn mark_mut(&mut self, name: &str) {
        self.muts.last_mut().unwrap().insert(name.to_string());
    }
    /// every binding currently in scope (innermost wins)
    fn all_bindings(&self) -> Vec<(String, Ty)> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for sc in self.scopes.iter().rev() {
            for (n, t) in sc {
                if seen.insert(n.clone()) {
                    out.push((n.clone(), t.clone()));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
    fn mark_deferred(&mut self, name: &str) {
        let d = self.loop_depth;
        self.deferred.last_mut().unwrap().insert(name.to_string(), (d, false));
    }
    fn scope_of(&self, name: &str) -> Option<usize> {
        (0..self.scopes.len()).rev().find(|i| self.scopes[*i].contains_key(name))
    }
    /// An immutable binding (not declared `mut`).
    fn is_immut(&self, name: &str) -> bool {
        match self.scope_of(name) {
            Some(i) => !self.muts[i].contains(name),
            None => false,
        }
    }
    /// The first assignment of a deferred binding: `Ok(())` and the binding is
    /// now (maybe) initialised; `Err(in_loop)` otherwise.
    fn first_assign(&mut self, name: &str) -> Result<(), bool> {
        let Some(i) = self.scope_of(name) else { return Err(false) };
        let depth = self.loop_depth;
        match self.deferred[i].get_mut(name) {
            Some((d, assigned)) => {
                if depth > *d {
                    Err(true)
                } else if *assigned {
                    Err(false)
                } else {
                    *assigned = true;
                    Ok(())
                }
            }
            None => Err(false),
        }
    }
    fn deferred_snapshot(&self) -> DeferredState {
        self.deferred.clone()
    }
    fn deferred_restore(&mut self, s: &DeferredState) {
        if s.len() == self.deferred.len() {
            self.deferred = s.clone();
        }
    }
    /// `self.deferred |= other` (a binding is maybe-assigned if either path assigned it).
    fn deferred_merge(&mut self, other: &DeferredState) {
        if other.len() != self.deferred.len() {
            return;
        }
        for (mine, theirs) in self.deferred.iter_mut().zip(other.iter()) {
            for (k, (_, a)) in theirs {
                if *a {
                    if let Some(e) = mine.get_mut(k) {
                        e.1 = true;
                    }
                }
            }
        }
    }
    fn get(&self, name: &str) -> Option<&Ty> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(name) {
                return Some(t);
            }
        }
        None
    }
}

/// Where a `?`, `throw` or `return` at the current lexical position
/// sends control (Phase 9, Document 11 §2-§4). A stack, innermost last.
///
/// Pillar I design point: a `try` block is NOT a separate error
/// mechanism -- it is just another `PropTarget` on the SAME stack a
/// function body uses, and `?` inside it is routed by the SAME
/// `route_result_error` code that routes `?` in a `fn` body. That shared
/// code path is what makes the Document 11 §3 desugaring equivalence
/// structural rather than coincidental.
enum PropTarget {
    /// An enclosing `fn` body; holds its declared return type (`()` if
    /// none was declared).
    FnRet(Ty),
    /// A `try { }` block currently being checked (Document 11 §3).
    Try(TryFrame),
    /// A closure body: the closure's own return type isn't tracked yet
    /// (Phase 7 gave closures capture analysis only), so `?`/`return`
    /// inside one is not validated -- silent, like every other
    /// unresolved construct in this checker, never a fabricated error.
    Opaque,
}

/// Error-propagation facts collected while checking one `try` block.
struct TryFrame {
    /// The error type of every `?`-on-`Result` and every `throw` inside
    /// the block, in source order.
    err_sources: Vec<Ty>,
    /// True if a `?` was applied to an expression whose type this
    /// checker couldn't resolve (stdlib functions before Phase 16, etc.).
    /// Then "no error sources found" is not evidence the block has none.
    saw_opaque: bool,
}

/// Owned snapshot of the top `PropTarget`, so callers can inspect it
/// and then call `&mut self` methods without holding a borrow.
enum TargetView {
    Fn(Ty),
    Try,
    Opaque,
}

/// Which propagation path a `PropagationRecord` describes.
#[derive(Debug, Clone, PartialEq)]
pub enum PropKind {
    /// `?` on a `Result`: the `Err` value is propagated.
    ResultErr,
    /// `?` on an `Option`: `None` is propagated.
    OptionNone,
}

/// One resolved error-propagation edge (Phase 9). Recorded identically
/// for `?` in a `fn` body and for `?`/`throw` inside a `try` block, so
/// two programs with the same propagation behavior yield equal record
/// lists -- this is the pre-codegen check for Document 11 §7's
/// "`try`/`catch` is byte-identical to the hand-written `?`-chain".
#[derive(Debug, Clone, PartialEq)]
pub struct PropagationRecord {
    pub kind: PropKind,
    /// The error type being propagated (`None` for `OptionNone`).
    pub source: Option<Ty>,
    /// The error type it lands in (`None` for `OptionNone`).
    pub target: Option<Ty>,
    /// True iff `source != target`, i.e. a `From` conversion runs.
    pub converted: bool,
}

/// One entry in `TypeChecker::loop_frames` — Phase 8.
struct LoopFrame {
    label: Option<String>,
    /// Only `LoopExpr::Loop` collects break values (Document 9 §3.1:
    /// only `loop` can be an expression) -- `while`/`for`/`do-while`
    /// still push a frame (so `break`/`continue` inside them resolves
    /// correctly), just never accumulate into `break_types`.
    collects_breaks: bool,
    break_types: Vec<Ty>,
}

impl TypeChecker {
    pub fn new() -> Self {
        TypeChecker {
            unsafe_depth: 0,
            structs: HashMap::new(),
            enums: HashMap::new(),
            closure_ret_seen: Vec::new(),
            cur_gen: None,
            await_ok: false,
            await_why: String::new(),
            cur_async_fn: None,
            future_info: HashMap::new(),
            async_fns: std::collections::HashSet::new(),
            future_spawns: Vec::new(),
            join_receivers: std::collections::HashSet::new(),
            chan_ops: std::collections::HashSet::new(),
            awaited_chan: None,
            select_copy: HashMap::new(),
            guard_exprs: std::collections::HashSet::new(),
            functions: HashMap::new(),
            traits: HashMap::new(),
            impls_by_type: HashMap::new(),
            mut_self_methods: std::collections::HashSet::new(),
            loop_frames: Vec::new(),
            prop_targets: Vec::new(),
            saw_unresolved: false,
            propagations: Vec::new(),
            expr_types: HashMap::new(),
            instances: HashMap::new(),
            method_instances: HashMap::new(),
            final_pass: false,
            no_os_threads: false,
            match_by_ref: std::collections::HashSet::new(),
            dyn_coercions: HashMap::new(),
            self_borrowed: false,
            cur_tparams: Vec::new(),
            cur_const_params: Vec::new(),
            cur_bound_args: Vec::new(),
            impl_choice: HashMap::new(),
            into_calls: HashMap::new(),
            copy_structs: std::collections::HashSet::new(),
            cur_bounds: Vec::new(),
            generic_impls: HashMap::new(),
            infer: Vec::new(),
            infer_info: Vec::new(),
            pending_bounds: Vec::new(),
            type_paths: HashMap::new(),
            inst_names: HashMap::new(),
            try_info: HashMap::new(),
            globals: HashMap::new(),
            self_type: None,
            errors: Vec::new(),
        }
    }

    /// Phase 10: the type the checker resolved for `expr` (see
    /// `expr_types`), if it was visited.
    pub fn type_of(&self, expr: &Expr) -> Option<&Ty> {
        self.expr_types.get(&(expr as *const Expr as usize))
    }

    /// Context-aware type resolution for positions where a user writes
    /// an explicit type annotation on an *expression* (a `let` binding,
    /// a cast target) — as opposed to the plain, context-free
    /// `resolve_type` free function used for struct/fn *declaration*
    /// registration. This is where Document 8 §8's `Matrix<f64, 2, 3>`
    /// actually needs full validation: arg count against the struct's
    /// declared generic parameters, and arg *kind* (a type argument
    /// where a type parameter is declared, a const value where a const
    /// parameter is declared).
    ///
    /// Scoped deliberately narrow rather than replacing `resolve_type`
    /// everywhere: struct/enum FIELD types and function PARAMETER type
    /// *registration* still use the plain function (so e.g. `fn
    /// foo(m: Matrix<f64,2,3>)`'s parameter type is registered as
    /// `Ty::Named("Matrix")`, args discarded, not validated) — flagged
    /// as a known scope boundary in PROGRESS.md rather than silently
    /// pretending full coverage, given the concrete exit-criteria
    /// example (Document 8 §9) is phrased as a direct expression, which
    /// this covers.
    fn resolve_type_full(&mut self, t: &Type, ctx: &str) -> Ty {
        if let Type::Named(name, args) = t {
            if !args.is_empty() {
                let generics = self.structs.get(name).map(|s| s.generics.clone())
                    .or_else(|| self.enums.get(name).map(|e| e.generics.clone()));
                if let Some(generics) = generics {
                    if args.len() != generics.len() {
                        self.errors.push(TypeError {
                            message: format!(
                                "`{}` expects {} generic argument(s), found {}",
                                name, generics.len(), args.len()
                            ),
                            context: ctx.into(),
                        });
                        return Ty::Named(name.clone());
                    }
                    let mut resolved = Vec::new();
                    let mut kind_error = false;
                    for (param, arg) in generics.iter().zip(args.iter()) {
                        match (param, arg) {
                            (GenericParam::Type { .. }, Type::ConstArg(_)) => {
                                self.errors.push(TypeError {
                                    message: format!("`{}`: expected a type argument, found a const value", name),
                                    context: ctx.into(),
                                });
                                kind_error = true;
                            }
                            (GenericParam::Type { .. }, ty) => {
                                resolved.push(GenericArg::Type(self.resolve_type_full(ty, ctx)));
                            }
                            (GenericParam::Const { .. }, Type::ConstArg(expr)) => {
                                match const_int_value(expr) {
                                    Some(n) => resolved.push(GenericArg::Const(n)),
                                    None => {
                                        self.errors.push(TypeError {
                                            message: format!("`{}`: const-generic argument must be an integer literal", name),
                                            context: ctx.into(),
                                        });
                                        kind_error = true;
                                    }
                                }
                            }
                            (GenericParam::Const { .. }, _) => {
                                self.errors.push(TypeError {
                                    message: format!("`{}`: expected a const value argument, found a type", name),
                                    context: ctx.into(),
                                });
                                kind_error = true;
                            }
                        }
                    }
                    if kind_error {
                        return Ty::Named(name.clone());
                    }
                    return Ty::Generic(name.clone(), resolved);
                }
            }
        }
        resolve_type(t)
    }

    pub fn check_program(&mut self, program: &Program) {
        // Phase 11a: items declared inside function bodies are hoisted (they
        // are checked and registered like top-level items; same-named nested
        // items of different functions are rejected by codegen).
        let items = crate::desugar::all_items(program);
        register_item_context(&items);
        self.copy_structs = items.iter().filter_map(|it| match &it.kind {
            ItemKind::Struct(s) if it.attrs.iter().any(|a| a.name == "copy") => Some(s.name.clone()),
            _ => None,
        }).collect();
        // Phase 11c C6: `@pack` / `@align(N)` (Document 13 §4.2/§4.3) are validated here.
        for it in &items {
            let is_struct = matches!(&it.kind, ItemKind::Struct(_));
            let name = match &it.kind { ItemKind::Struct(s) => s.name.clone(), ItemKind::Enum(e) => e.name.clone(), _ => String::new() };
            let has = |n: &str| it.attrs.iter().any(|a| a.name == n);
            for a in &it.attrs {
                let bad = |m: String| TypeError { message: m, context: name.clone() };
                match a.name.as_str() {
                    "pack" | "align" if !is_struct => self.errors.push(bad(format!("`@{}` applies to structs only (Document 13 §4)", a.name))),
                    "pack" if !a.args.is_empty() => self.errors.push(bad("`@pack` takes no arguments (Document 13 §4.2)".into())),
                    "align" => match a.args.as_slice() {
                        [Expr::Literal(Literal::Int(s))] => match s.replace('_', "").parse::<u64>() {
                            Ok(n) if n.is_power_of_two() && n <= 1 << 28 => {}
                            _ => self.errors.push(bad(format!("`@align({})`: the alignment must be a power of two (Document 13 §4.3)", s))),
                        },
                        _ => self.errors.push(bad("`@align` takes one integer literal, e.g. `@align(64)` (Document 13 §4.3)".into())),
                    },
                    _ => {}
                }
            }
            if has("pack") && has("align") {
                self.errors.push(TypeError { message: "`@pack` and `@align(N)` cannot be combined on one struct (their layouts conflict)".into(), context: name.clone() });
            }
        }
        // Pass 1: register all struct/enum/trait data shapes and fn
        // signatures first, so forward references (a function defined
        // before a struct it uses, or mutual struct references) resolve
        // regardless of declaration order.
        for item in &items {
            self.register_item(item);
        }
        self.check_type_layouts();
        // Pass 2: register and validate every `impl` block -- run only
        // after pass 1 so a trait declared textually *after* its impl
        // still resolves correctly, and so the orphan-rule / required-
        // method-completeness checks have the full struct/enum/trait
        // picture available regardless of declaration order.
        for item in &items {
            self.register_impls(item);
        }
        for item in &items {
            if let ItemKind::Impl(im) = &item.kind {
                for ii in &im.items {
                    if let ImplItem::Fn(f) = ii {
                        if f.is_async {
                            self.async_fns.insert(format!("{}::{}", im.target.name, f.name));
                        }
                    }
                }
            }
        }
        // Pass 3: type-check every function body (can now resolve
        // method calls via `impls_by_type`/`traits`).
        for item in &items {
            self.check_item(item);
        }
        self.resolve_future_spawns();
        // Pass 4 (Phase 11b-2): resolve inference variables (Doc 5 §4) and report the
        // ones nothing ever fixed.
        self.finalize_inference();
    }

    fn register_item(&mut self, item: &Item) {
        match &item.kind {
            ItemKind::Const(c) => {
                self.globals.insert(c.name.clone(), resolve_type(&c.ty));
            }
            ItemKind::Static(c) => {
                self.globals.insert(c.name.clone(), resolve_type(&c.ty));
            }
            ItemKind::Struct(s) => {
                let generics = s.generics.0.clone();
                let type_param_names: Vec<String> = generics.iter().filter_map(|g| match g {
                    GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => Some(name.clone()),
                }).collect();
                let (fields, is_tuple) = match &s.body {
                    StructBody::Named(fs) => (
                        fs.iter().map(|f| (f.name.clone(), mark_type_params(resolve_type(&f.ty), &type_param_names))).collect(),
                        false,
                    ),
                    StructBody::Tuple(ts) => (
                        ts.iter().enumerate().map(|(i, t)| (i.to_string(), mark_type_params(resolve_type(t), &type_param_names))).collect(),
                        true,
                    ),
                    StructBody::Unit => (Vec::new(), false),
                };
                self.structs.insert(s.name.clone(), StructShape { fields, is_tuple, generics });
            }
            ItemKind::Enum(e) => {
                let generics = e.generics.0.clone();
                let type_param_names: Vec<String> = generics.iter().filter_map(|g| match g {
                    GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => Some(name.clone()),
                }).collect();
                let variants = e.variants.iter()
                    .map(|v| (v.name.clone(), v.data.iter().map(|t| mark_type_params(resolve_type(t), &type_param_names)).collect()))
                    .collect();
                self.enums.insert(e.name.clone(), EnumShape { variants, generics });
            }
            ItemKind::Fn(f) => {
                let generics = f.generics.0.clone();
                let type_param_names: Vec<String> = generics.iter().filter_map(|g| match g {
                    GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => Some(name.clone()),
                }).collect();
                let params = f.params.iter()
                    .filter(|p| p.name != "self")
                    .map(|p| arg_ty(p, mark_type_params(resolve_type(&p.ty), &type_param_names)))
                    .collect();
                let ret = f.return_type.as_ref()
                    .map(|t| mark_type_params(resolve_type(t), &type_param_names))
                    .unwrap_or(Ty::Unit);
                // `async fn f() -> T` is called as a function returning `Future<T>` (Doc 12 §3.1)
                let ret = if f.is_async { future_of(ret) } else { ret };
                if f.is_async {
                    self.async_fns.insert(f.name.clone());
                }
                let bounds = fn_bounds(f);
                let bound_args = fn_bound_args(f, &type_param_names);
                self.functions.insert(f.name.clone(), FunctionShape { params, ret, generics, bounds, bound_args });
            }
            ItemKind::Trait(t) => {
                let tgen: Vec<String> = t.generics.0.iter().filter_map(|g| match g {
                    GenericParam::Type { name, .. } => Some(name.clone()),
                    GenericParam::Const { .. } => None,
                }).collect();
                let methods = t.items.iter().filter_map(|ti| match ti {
                    TraitItem::Fn(f) => {
                        let own = generic_names(&f.generics);
                        let params = f.params.iter()
                            .filter(|p| p.name != "self")
                            .map(|p| mark_type_params(mark_type_params(resolve_type(&p.ty), &tgen), &own))
                            .collect();
                        let ret = f.return_type.as_ref().map(|r| mark_type_params(mark_type_params(resolve_type(r), &tgen), &own)).unwrap_or(Ty::Unit);
                        Some((f.name.clone(), FnSig { params, ret, has_default_body: f.body.is_some(), own, own_bounds: Vec::new() }))
                    }
                    TraitItem::AssocType(_) => None,
                }).collect();
                let assoc_types: Vec<String> = t.items.iter().filter_map(|ti| if let TraitItem::AssocType(n) = ti { Some(n.clone()) } else { None }).collect();
                self.traits.insert(t.name.clone(), TraitShape { methods, assoc_types, generics: tgen });
            }
            ItemKind::Mod(m) => {
                for inner in &m.items {
                    self.register_item(inner);
                }
            }
            _ => {}
        }
    }

    /// Pass 2: register every `impl` block's methods into
    /// `impls_by_type`, and validate the two things Document 25 §2.3's
    /// exit criteria requires for this phase: the orphan-rule check
    /// (Document 7 §5) and required-trait-method completeness
    /// (Document 7 §4.2/§4.3 — every non-default trait method must be
    /// provided).
    fn register_impls(&mut self, item: &Item) {
        if let ItemKind::Impl(impl_decl) = &item.kind {
            if self.is_template_impl(impl_decl) {
                let gnames: Vec<String> = impl_decl.generics.0.iter().map(|g| match g {
                    GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone(),
                }).collect();
                let self_raw = resolve_type(&Type::Named(impl_decl.target.name.clone(), impl_decl.target.args.clone()));
                let self_marked = mark_type_params(self_raw, &gnames);
                let target_args: Vec<Ty> = match &self_marked {
                    Ty::Generic(_, a) => a.iter().map(garg_ty).collect(),
                    _ => Vec::new(),
                };
                let self_subst: HashMap<String, Ty> = std::iter::once(("Self".to_string(), self_marked.clone())).collect();
                let conv = |ty: &Type| -> Ty {
                    let r = mark_type_params(mark_type_params(resolve_type(ty), &gnames), &["Self".to_string()]);
                    substitute_type_params(&r, &self_subst)
                };
                let methods: HashMap<String, GMethod> = impl_decl.items.iter().filter_map(|ii| match ii {
                    ImplItem::Fn(f) => {
                        let own = generic_names(&f.generics);
                        let own_bounds = if own.is_empty() { Vec::new() } else { fn_bounds(f) };
                        Some((f.name.clone(), GMethod {
                            params: f.params.iter().filter(|p| p.name != "self").map(|p| arg_ty(p, mark_type_params(conv(&p.ty), &own))).collect(),
                            ret: f.return_type.as_ref().map(|t| mark_type_params(conv(t), &own)).unwrap_or(Ty::Unit),
                            own,
                            own_bounds,
                        }))
                    }
                    ImplItem::AssocType(..) => None,
                }).collect();
                let trait_name = impl_decl.trait_ref.as_ref().map(|tr| tr.name.clone());
                let trait_args: Vec<Ty> = impl_decl.trait_ref.as_ref().map(|tr| tr.args.iter().map(|a| conv(a)).collect()).unwrap_or_default();
                if let Some(tn) = &trait_name {
                    let have_m: std::collections::HashSet<String> = methods.keys().cloned().collect();
                    self.check_impl_completeness(tn, &impl_decl.target.name, &have_m, impl_decl);
                }
                self.generic_impls.entry(impl_decl.target.name.clone()).or_default().push(GenericImpl { generics: gnames, target_args, trait_name, trait_args, methods });
                return;
            }
            let target_name = impl_decl.target.name.clone();
            let trait_name = impl_decl.trait_ref.as_ref().map(|tr| tr.name.clone());
            // Same `Self`-substitution as `check_fn` (see its doc
            // comment), applied here too so a *registered* method
            // signature (what `resolve_method` hands back to a real
            // call site) has `Self` resolved to the concrete target
            // type, not just the body-checking pass. Consistent with
            // `check_item`'s `ItemKind::Impl` branch, which builds the
            // same `Ty::Named(target.name)` self-type — generic impl
            // targets aren't handled at all yet (Phase 4/5 doesn't
            // consult `impl_decl.generics` anywhere), so this is exactly
            // as simplified as the rest of the impl-checking pipeline
            // already is, not a new gap introduced here.
            let self_ty = resolve_type(&Type::Primitive(target_name.clone()));
            let self_subst: HashMap<String, Ty> = std::iter::once(("Self".to_string(), self_ty)).collect();
            let resolve_with_self = |ty: &Type| -> Ty {
                substitute_type_params(&mark_type_params(resolve_type(ty), &["Self".to_string()]), &self_subst)
            };

            let self_ty_for_sig = self_subst.get("Self").cloned().unwrap_or(Ty::Unit);
            let impl_trait_args: Vec<Ty> = impl_decl.trait_ref.as_ref()
                .map(|tr| tr.args.iter().map(resolve_type).collect::<Vec<Ty>>())
                .unwrap_or_default();
            let methods: HashMap<String, FnSig> = impl_decl.items.iter().filter_map(|ii| match ii {
                ImplItem::Fn(f) => {
                    let own = generic_names(&f.generics);
                    let params = f.params.iter()
                        .filter(|p| p.name != "self")
                        .map(|p| arg_ty(p, mark_type_params(resolve_with_self(&p.ty), &own)))
                        .collect();
                    let ret = f.return_type.as_ref().map(|t| mark_type_params(resolve_with_self(t), &own)).unwrap_or(Ty::Unit);
                    let ret = if f.is_async { future_of(ret) } else { ret };
                    let own_bounds = if own.is_empty() { Vec::new() } else { fn_bounds(f) };
                    Some((f.name.clone(), FnSig { params, ret, has_default_body: true, own, own_bounds }))
                }
                ImplItem::AssocType(..) => None,
            }).collect();

            if let Some(tn) = &trait_name {
                // Document 7 §5's orphan rule, grounded via Document 15
                // §3.2's `use`/`import` distinction: Phase 4 doesn't have
                // the real module/package system yet (Document 15 is
                // Phase 14), so "defined in the current package" is
                // approximated here as "declared locally in this
                // Program" (a `trait`/`struct`/`enum` item actually
                // present) -- anything not locally declared is treated
                // as foreign, consistent with how `import` (cross-
                // package) vs `use` (same-package) already distinguish
                // these in the parsed AST. Flagged for sign-off, same as
                // every other spec-grounded extension in prior phases.
                let trait_is_local = self.traits.contains_key(tn);
                let type_is_local = self.structs.contains_key(&target_name) || self.enums.contains_key(&target_name);
                if !trait_is_local && !type_is_local {
                    self.errors.push(TypeError {
                        message: format!(
                            "orphan rule violation: `impl {} for {}` is not allowed -- neither the trait nor the type is defined in the current package (Document 7 §5)",
                            tn, target_name
                        ),
                        context: format!("impl {} for {}", tn, target_name),
                    });
                }

                {
                    let have_m: std::collections::HashSet<String> = methods.keys().cloned().collect();
                    self.check_impl_assoc_types(tn, &target_name, impl_decl);
                    let _ = have_m;
                }
                // Required-method completeness -- only checkable when
                // the trait itself is locally declared (a foreign
                // trait's full method list isn't known to this checker).
                if let Some(shape) = self.traits.get(tn).cloned() {
                    for (mname, sig) in &shape.methods {
                        if self.final_pass && !sig.own.is_empty() {
                            continue;
                        }
                        if !sig.has_default_body && !methods.contains_key(mname) {
                            self.errors.push(TypeError {
                                message: format!(
                                    "`impl {} for {}` is missing required method `{}` (Document 7 §4.2/§4.3)",
                                    tn, target_name, mname
                                ),
                                context: format!("impl {} for {}", tn, target_name),
                            });
                        }
                    }
                    // The impl's method must have the trait's shape (Phase 11c C6): same number of
                    // parameters; for the compiler-known `Allocator`, whose methods the compiler calls
                    // itself, the exact parameter/return types and a `borrow mut self` receiver.
                    for (mname, sig) in &shape.methods {
                        let Some(m) = methods.get(mname) else { continue };
                        if self.final_pass && !sig.own.is_empty() {
                            continue;
                        }
                        let ctx = format!("impl {} for {}", tn, target_name);
                        if m.params.len() != sig.params.len() {
                            self.errors.push(TypeError {
                                message: format!("method `{}` of `impl {} for {}` takes {} parameter(s) but the trait declares {}", mname, tn, target_name, m.params.len(), sig.params.len()),
                                context: ctx.clone(),
                            });
                        } else if tn != "Allocator" {
                            // Document 7 §9.6 (Phase 12 M0): parameter and return types must equal the
                            // trait's after substituting `Self` and the trait's generic arguments.
                            // Types that are still open (type parameters of a generic impl, associated
                            // type projections) are not compared here.
                            let mut subst: HashMap<String, Ty> = HashMap::new();
                            subst.insert("Self".to_string(), self_ty_for_sig.clone());
                            for (g, a) in shape.generics.iter().zip(impl_trait_args.iter()) {
                                subst.insert(g.clone(), a.clone());
                            }
                            let exp_params: Vec<Ty> = sig.params.iter().map(|t| replace_named_self(&substitute_type_params(t, &subst), &self_ty_for_sig)).collect();
                            let exp_ret = replace_named_self(&substitute_type_params(&sig.ret, &subst), &self_ty_for_sig);
                            for (i, (have, want)) in m.params.iter().zip(exp_params.iter()).enumerate() {
                                if !ty_is_open(have) && !ty_is_open(want) && have != want {
                                    self.errors.push(TypeError {
                                        message: format!("method `{}` of `impl {} for {}`: parameter {} has type `{}` but the trait declares `{}` (Document 7 §9.6)", mname, tn, target_name, i + 1, have, want),
                                        context: ctx.clone(),
                                    });
                                }
                            }
                            if !ty_is_open(&m.ret) && !ty_is_open(&exp_ret) && m.ret != exp_ret {
                                self.errors.push(TypeError {
                                    message: format!("method `{}` of `impl {} for {}` returns `{}` but the trait declares `{}` (Document 7 §9.6)", mname, tn, target_name, m.ret, exp_ret),
                                    context: ctx.clone(),
                                });
                            }
                        } else if tn == "Allocator" && (m.params != sig.params || m.ret != sig.ret) {
                            self.errors.push(TypeError {
                                message: format!("method `{}` of `impl Allocator for {}` must have the signature declared by `Allocator` (Document 13 §3.2: `alloc(borrow mut self, size: usize, align: usize) -> *mut u8`, `dealloc(borrow mut self, ptr: *mut u8, size: usize)`)", mname, target_name),
                                context: ctx.clone(),
                            });
                        }
                        if tn == "Allocator" {
                            let recv = impl_decl.items.iter().find_map(|ii| match ii {
                                ImplItem::Fn(f) if f.name == *mname => f.params.iter().find(|p| p.name == "self").map(|p| p.ownership.clone()),
                                _ => None,
                            });
                            if recv != Some(OwnershipMod::BorrowMut) {
                                self.errors.push(TypeError {
                                    message: format!("method `{}` of `impl Allocator for {}` must take `borrow mut self` (Document 13 §3.2)", mname, target_name),
                                    context: ctx,
                                });
                            }
                        }
                    }
                }
            }

            let trait_args: Vec<Ty> = impl_decl.trait_ref.as_ref()
                .map(|tr| tr.args.iter().map(resolve_type).collect::<Vec<Ty>>())
                .unwrap_or_default();
            if let Some(tn) = &trait_name {
                let dup = self.impls_by_type.get(&target_name).map(|v| v.iter().any(|r| r.trait_name.as_deref() == Some(tn.as_str()) && r.trait_args == trait_args)).unwrap_or(false);
                if dup {
                    self.errors.push(TypeError {
                        message: format!("conflicting implementations of `{}` for `{}` (Document 7 §5: a trait is implemented at most once per type and argument list)", trait_label(tn, &trait_args), target_name),
                        context: format!("impl {} for {}", tn, target_name),
                    });
                }
            }
            for ii in &impl_decl.items {
                if let ImplItem::Fn(f) = ii {
                    if f.params.iter().any(|p| p.name == "self" && p.ownership == OwnershipMod::BorrowMut) {
                        self.mut_self_methods.insert((target_name.clone(), f.name.clone()));
                    }
                }
            }
            self.impls_by_type.entry(target_name).or_default().push(ImplRecord { trait_name, trait_args, methods });
        } else if let ItemKind::Mod(m) = &item.kind {
            for inner in &m.items {
                self.register_impls(inner);
            }
        }
    }

    /// An `impl` is a *template* (its bodies are checked on the monomorphized
    /// copies) when it has its own type parameters, or when it targets a generic
    /// struct/enum with explicit arguments (`impl Container for Stack<i32>`,
    /// `impl Stack<i32> { .. }` -- Doc 8 §5).
    fn is_template_impl(&self, d: &ImpDeclAlias) -> bool {
        if !d.generics.0.is_empty() {
            return true;
        }
        let tn = &d.target.name;
        !d.target.args.is_empty()
            && (self.structs.get(tn).map(|s| !s.generics.is_empty()).unwrap_or(false)
                || self.enums.get(tn).map(|e| !e.generics.is_empty()).unwrap_or(false))
    }

    /// Doc 8 §5 / Doc 7 §4.2: an `impl` must provide every associated type the
    /// trait declares and nothing the trait does not declare.
    fn check_impl_assoc_types(&mut self, tn: &str, target: &str, d: &ImpDeclAlias) {
        let Some(shape) = self.traits.get(tn).cloned() else { return };
        let provided: Vec<&String> = d.items.iter().filter_map(|ii| if let ImplItem::AssocType(n, _) = ii { Some(n) } else { None }).collect();
        for a in &shape.assoc_types {
            if !provided.iter().any(|p| *p == a) {
                self.errors.push(TypeError {
                    message: format!("`impl {} for {}` is missing associated type `{}` (declare `type {} = ...;`, Document 8 §5)", tn, target, a, a),
                    context: format!("impl {} for {}", tn, target),
                });
            }
        }
        for p in provided {
            if !shape.assoc_types.contains(p) {
                self.errors.push(TypeError {
                    message: format!("`impl {} for {}` defines associated type `{}` which trait `{}` does not declare (Document 8 §5)", tn, target, p, tn),
                    context: format!("impl {} for {}", tn, target),
                });
            }
        }
    }

    /// Required-method and associated-type completeness for template impls.
    fn check_impl_completeness(&mut self, tn: &str, target: &str, have: &std::collections::HashSet<String>, d: &ImpDeclAlias) {
        self.check_impl_assoc_types(tn, target, d);
        if let Some(shape) = self.traits.get(tn).cloned() {
            for (mname, sig) in &shape.methods {
                if self.final_pass && !sig.own.is_empty() {
                    continue;
                }
                if !sig.has_default_body && !have.contains(mname) {
                    self.errors.push(TypeError {
                        message: format!("`impl {} for {}` is missing required method `{}` (Document 7 §4.2/§4.3)", tn, target, mname),
                        context: format!("impl {} for {}", tn, target),
                    });
                }
            }
        }
    }

    /// Does the template impl `imp` apply to `Name<gargs>`? Binds the impl's own
    /// parameters and requires every (possibly concrete) target argument to match.
    fn impl_subst(&self, imp: &GenericImpl, gargs: &[GenericArg]) -> Option<HashMap<String, Ty>> {
        let mut subst: HashMap<String, Ty> = HashMap::new();
        for (ta, ga) in imp.target_args.iter().zip(gargs.iter()) {
            unify_infer(ta, &garg_ty(ga), &mut subst);
        }
        let ok = imp.target_args.iter().zip(gargs.iter()).all(|(ta, ga)| substitute_type_params(ta, &subst) == garg_ty(ga));
        if ok { Some(subst) } else { None }
    }

    fn check_item(&mut self, item: &Item) {
        if let ItemKind::Trait(t) = &item.kind {
            for ti in &t.items {
                if let TraitItem::Fn(f) = ti {
                    if f.is_async {
                        self.errors.push(TypeError {
                            message: format!("`async fn {}` in a trait: async trait methods are not part of Mountain 1.0 (Document 12 §11.4); return a `Future<T>` from an ordinary method or use an `async fn` in an `impl` block", f.name),
                            context: t.name.clone(),
                        });
                    }
                }
            }
        }
        match &item.kind {
            ItemKind::Fn(f) => self.check_fn(f, None),
            ItemKind::Impl(impl_decl) if self.is_template_impl(impl_decl) => {
                // Generic impl: bodies are checked on the monomorphized copies.
            }
            ItemKind::Impl(impl_decl) => {
                let self_ty = resolve_type(&Type::Primitive(impl_decl.target.name.clone()));
                for ii in &impl_decl.items {
                    if let ImplItem::Fn(f) = ii {
                        self.check_fn(f, Some(&self_ty));
                    }
                }
            }
            ItemKind::Mod(m) => {
                for inner in &m.items {
                    self.check_item(inner);
                }
            }
            ItemKind::Const(c) => self.check_global_init(&c.name, &c.ty, &c.value),
            ItemKind::Static(c) => {
                self.atomic_types_in(&c.ty, &c.name);
                self.guard_escape_in(&c.ty, &c.name, "a `static`");
                self.check_global_init(&c.name, &c.ty, &c.value)
            }
            ItemKind::Struct(sd) => {
                let ctx = sd.name.clone();
                if item.attrs.iter().any(|a| a.name == "pack") {
                    let fields: Vec<&Type> = match &sd.body {
                        StructBody::Named(fs) => fs.iter().map(|f| &f.ty).collect(),
                        StructBody::Tuple(ts) => ts.iter().collect(),
                        StructBody::Unit => Vec::new(),
                    };
                    for ft in fields {
                        if format!("{:?}", resolve_type(ft)).contains("\"Atomic\"") {
                            self.errors.push(TypeError {
                                message: format!("`{}` is `@pack` and holds an `Atomic<T>`: a packed field may be misaligned, and atomic instructions need the natural alignment of the value (Document 14 §1)", sd.name),
                                context: ctx.clone(),
                            });
                        }
                        let dbg = format!("{:?}", resolve_type(ft));
                        if ["\"Mutex\"", "\"RwLock\"", "\"Spinlock\""].iter().any(|n| dbg.contains(n)) {
                            self.errors.push(TypeError {
                                message: format!("`{}` is `@pack` and holds a lock: a packed field may be misaligned, and a lock's atomic words need their natural alignment (Document 14 §9.5)", sd.name),
                                context: ctx.clone(),
                            });
                        }
                    }
                }
                match &sd.body {
                    StructBody::Named(fs) => fs.iter().for_each(|f| { self.atomic_types_in(&f.ty, &ctx); self.guard_escape_in(&f.ty, &ctx, "a struct field"); }),
                    StructBody::Tuple(ts) => ts.iter().for_each(|t| { self.atomic_types_in(t, &ctx); self.guard_escape_in(t, &ctx, "a struct field"); }),
                    StructBody::Unit => {}
                }
            }
            ItemKind::Enum(ed) => {
                let ctx = ed.name.clone();
                for v in &ed.variants {
                    v.data.iter().for_each(|t| { self.atomic_types_in(t, &ctx); self.guard_escape_in(t, &ctx, "an enum variant"); });
                }
            }
            _ => {}
        }
    }

    /// Every `Atomic<T>` written in a declaration must use an element type of Document 14 §9.4.
    fn atomic_types_in(&mut self, ty: &Type, ctx: &str) {
        fn walk(tc: &mut TypeChecker, t: &Ty, ctx: &str) {
            match t {
                Ty::Generic(n, args) => {
                    if n == "Atomic" {
                        if let Some(GenericArg::Type(e)) = args.first() {
                            tc.check_atomic_elem(e, ctx);
                        }
                    }
                    for a in args {
                        if let GenericArg::Type(x) = a {
                            walk(tc, x, ctx);
                        }
                    }
                }
                Ty::Ref(_, i) | Ty::RawPtr(_, i) | Ty::Array(i) | Ty::Fixed(i, _) | Ty::OptionTy(i) => walk(tc, i, ctx),
                Ty::Tuple(v) => v.iter().for_each(|x| walk(tc, x, ctx)),
                Ty::ResultTy(a, b) => {
                    walk(tc, a, ctx);
                    walk(tc, b, ctx);
                }
                _ => {}
            }
        }
        let t = resolve_type(ty);
        walk(self, &t, ctx);
    }

    /// A lock guard borrows its lock for as long as it lives, and Mountain has no lifetimes to express
    /// that across a function boundary or inside another value (Document 6 §5): a guard may not be a
    /// function's result, a struct field, an enum payload or a `static`. Keep it in a local and let it drop.
    fn guard_escape_in(&mut self, ty: &Type, ctx: &str, place: &str) {
        let t = resolve_type(ty);
        if crate::locks::mentions_guard(&t) {
            self.errors.push(TypeError {
                message: format!(
                    "a lock guard cannot be {} (`{}`): it borrows the lock it came from and Mountain has no lifetimes to say how long (Document 6 §5, Document 14 §9.5); keep the guard in a local variable, or pass the lock itself (`borrow Mutex<T>`) and lock inside the callee",
                    place, t
                ),
                context: ctx.into(),
            });
        }
    }

    /// Phase 11a: a `const`/`static` initializer must have the declared type.
    fn check_global_init(&mut self, name: &str, ty: &Type, value: &Expr) {
        let declared = resolve_type(ty);
        let mut env = Env::new();
        // `check_expr` reports a mismatch against `declared` itself.
        self.check_expr(value, Some(&declared), &mut env, name);
    }

    fn check_fn(&mut self, f: &FnDecl, self_ty: Option<&Ty>) {
        for p in f.params.iter().filter(|p| p.name != "self") {
            self.atomic_types_in(&p.ty, &f.name);
        }
        if let Some(r) = &f.return_type {
            self.atomic_types_in(r, &f.name);
            self.guard_escape_in(r, &f.name, "a return type");
        }
        let tp: Vec<String> = f.generics.0.iter().filter_map(|g| match g {
            GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => Some(name.clone()),
        }).collect();
        let cp: Vec<String> = f.generics.0.iter().filter_map(|g| match g {
            GenericParam::Const { name, .. } => Some(name.clone()),
            _ => None,
        }).collect();
        let saved = std::mem::replace(&mut self.cur_tparams, tp);
        let saved_c = std::mem::replace(&mut self.cur_const_params, cp);
        let saved_b = std::mem::replace(&mut self.cur_bounds, fn_bounds(f));
        let saved_ba = std::mem::replace(&mut self.cur_bound_args, fn_bound_args(f, &[]));
        self.check_fn_inner(f, self_ty);
        self.cur_bound_args = saved_ba;
        self.cur_const_params = saved_c;
        self.cur_tparams = saved;
        self.cur_bounds = saved_b;
    }

    /// Whether values of `t` are trivially duplicable (`copy`, Doc 3 Category C / Doc 23 §17.8).
    /// Type parameters and unresolved inference variables are given the benefit of the doubt
    /// here: the instantiated copy is checked again with the concrete type.
    pub fn is_copy_ty(&self, t: &Ty) -> bool {
        match t {
            Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize
            | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Usize
            | Ty::F32 | Ty::F64 | Ty::Bool | Ty::Char | Ty::Unit | Ty::Never | Ty::ConstVal(_) => true,
            Ty::Ref(m, _) => !*m,
            Ty::RawPtr(..) => true,
            Ty::Fixed(i, _) | Ty::SymFixed(i, _) => self.is_copy_ty(i),
            Ty::Tuple(ts) => ts.iter().all(|x| self.is_copy_ty(x)),
            Ty::Named(n) => self.cur_tparams.contains(n) || self.copy_structs.contains(n),
            Ty::Generic(n, args) => self.copy_structs.contains(n.split('$').next().unwrap_or(n))
                && args.iter().all(|a| match a { GenericArg::Type(x) => self.is_copy_ty(x), GenericArg::Const(_) => true }),
            Ty::TypeParam(_) | Ty::Infer(_) => true,
            _ => false,
        }
    }

    /// True if `t` mentions a type parameter of the function being checked
    /// (generic bodies are checked generically; such types are not concrete).
    fn mentions_tparam(&self, t: &Ty) -> bool {
        if format!("{:?}", t).contains("TypeParam") {
            return true;
        }
        format!("{}", t)
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|tok| self.cur_tparams.iter().any(|p| p == tok))
    }

    fn check_fn_inner(&mut self, f: &FnDecl, self_ty: Option<&Ty>) {
        let Some(body) = &f.body else { return };
        let mut env = Env::new();
        // When checking a method body (`self_ty` is `Some`), any
        // parameter/return type written as `Self` (Document 7 §4.1's
        // own canonical trait-method example, `other: borrow Self`)
        // must resolve to the enclosing `impl`'s concrete target type,
        // not stay as an unresolved `Ty::Named("Self")` placeholder —
        // the three Phase 5 test failures this fixes specifically
        // needed `compareTo`'s `Self` parameter to resolve to `i32`
        // inside `impl Comparable for i32`. Reuses the existing
        // mark-then-substitute pipeline already built for ordinary
        // generic type parameters (`mark_type_params` +
        // `substitute_type_params`) rather than writing a separate
        // substitution mechanism — "Self" is treated as if it were a
        // one-element generic parameter list scoped to this single
        // function-checking call, which is structurally exactly what
        // it is.
        let self_subst: HashMap<String, Ty> = match self_ty {
            Some(t) => std::iter::once(("Self".to_string(), t.clone())).collect(),
            None => HashMap::new(),
        };
        let resolve_with_self = |ty: &Type| -> Ty {
            let raw = resolve_type(ty);
            if self_ty.is_some() {
                substitute_type_params(&mark_type_params(raw, &["Self".to_string()]), &self_subst)
            } else {
                raw
            }
        };
        let saved_self_type = self.self_type.take();
        self.self_type = self_ty.cloned();
        self.self_borrowed = false;
        for p in &f.params {
            if p.name == "self" {
                if let Some(t) = self_ty {
                    self.self_borrowed = matches!(p.ownership, OwnershipMod::Borrow | OwnershipMod::BorrowMut);
                    env.insert("self".to_string(), t.clone());
                    if p.ownership == OwnershipMod::BorrowMut {
                        env.mark_mut("self");
                    }
                }
                continue;
            }
            let pty = resolve_with_self(&p.ty);
            if let Some(d) = &p.default {
                // Document 10 §2.1: the default value must have the parameter's type.
                let mut denv = Env::new();
                let dt = self.check_expr(d, Some(&pty), &mut denv, &f.name);
                if dt != pty && dt != Ty::Never {
                    self.errors.push(TypeError {
                        message: format!("default value of parameter `{}` has type `{}`, expected `{}`", p.name, dt, pty),
                        context: f.name.clone(),
                    });
                }
            }
            if p.is_variadic {
                // Document 10 §2.3: inside the function a variadic parameter
                // is the sequence of the extra arguments; Phase 11a passes it
                // as a (stack-backed) slice view `&[T]`.
                env.insert(p.name.clone(), Ty::Ref(false, Box::new(Ty::Array(Box::new(pty)))));
            } else {
                env.insert(p.name.clone(), pty);
                if p.ownership == OwnershipMod::BorrowMut || p.is_mut {
                    env.mark_mut(&p.name);
                }
            }
        }
        let expected_ret = f.return_type.as_ref().map(|t| resolve_with_self(t));
        // Phase 12 M2 (Doc 9 §4, §8.5): `fn g(..) -> Generator<T>` whose body contains `yield`
        // is a generator function.
        let gen_item = expected_ret.as_ref().and_then(generator_item).filter(|_| crate::generator::block_has_yield(body));
        if gen_item.is_some() {
            // the frame owns every parameter: a borrowed parameter could dangle after the call returns
            for p in &f.params {
                let what = if p.name == "self" { "`self`".to_string() } else { format!("parameter `{}`", p.name) };
                if p.is_variadic {
                    self.errors.push(TypeError {
                        message: format!("generator function `{}`: variadic {} is not allowed; a generator owns all of its parameters (pass a `[T]` by value instead)", f.name, what),
                        context: f.name.clone(),
                    });
                } else if matches!(p.ownership, OwnershipMod::Borrow | OwnershipMod::BorrowMut) {
                    self.errors.push(TypeError {
                        message: format!("generator function `{}`: {} is passed by `borrow`; a generator outlives the call and owns all of its parameters, so pass {} by value", f.name, what, if p.name == "self" { "`self`" } else { "it" }),
                        context: f.name.clone(),
                    });
                } else if p.name != "self" && ty_borrows(&resolve_with_self(&p.ty)) {
                    // the other spelling: `x: borrow T` / `x: borrow mut T` / any reference type (Doc 12 §11.11 item 4)
                    self.errors.push(TypeError {
                        message: format!("generator function `{}`: {} has the borrowed type `{}`; a generator outlives the call and owns all of its parameters, so pass it by value (Document 9 §8.6)", f.name, what, resolve_with_self(&p.ty)),
                        context: f.name.clone(),
                    });
                }
            }
        }
        // Phase 12 M4 (Doc 12 §11.4): an `async fn`'s frame outlives the call (generator rules for
        // parameters); `?`, `throw` and `return value;` are allowed and use the declared type.
        if f.is_async && f.body.as_ref().map_or(false, crate::generator::block_has_yield) && matches!(&f.return_type, Some(Type::Named(n, _)) if n == "Generator") {
            self.errors.push(TypeError {
                message: format!("`async` generators are not supported: `async fn {}` yields; use a generator function (`fn ... -> Generator<T>`) or an `async fn` that returns one value (Document 21 §9.13 item 6, Document 12 §11.4)", f.name),
                context: f.name.clone(),
            });
        }
        if f.is_async {
            for p in &f.params {
                let what = if p.name == "self" { "`self`".to_string() } else { format!("parameter `{}`", p.name) };
                if p.is_variadic {
                    self.errors.push(TypeError {
                        message: format!("`async fn {}`: variadic {} is not allowed; the future owns all of its parameters (pass a `[T]` by value instead)", f.name, what),
                        context: f.name.clone(),
                    });
                } else if matches!(p.ownership, OwnershipMod::Borrow | OwnershipMod::BorrowMut) {
                    let hint = if p.name == "self" { "an `async fn` method takes `self` by value or no `self` (a `borrow self` async method is not supported in 1.0)" } else { "pass it by value" };
                    self.errors.push(TypeError {
                        message: format!("`async fn {}`: {} is passed by `borrow`; the future outlives the call and owns all of its parameters, so {}", f.name, what, hint),
                        context: f.name.clone(),
                    });
                } else if p.name != "self" && ty_borrows(&resolve_with_self(&p.ty)) {
                    self.errors.push(TypeError {
                        message: format!("`async fn {}`: {} has the borrowed type `{}`; the future outlives the call and owns all of its parameters, so pass it by value (Document 12 §11.11)", f.name, what, resolve_with_self(&p.ty)),
                        context: f.name.clone(),
                    });
                }
            }
        }
        let async_key = if f.is_async {
            Some(match self_ty {
                Some(Ty::Named(n)) => format!("{}::{}", n, f.name),
                _ => f.name.clone(),
            })
        } else {
            None
        };
        let saved_await = (self.await_ok, std::mem::take(&mut self.await_why), self.cur_async_fn.take());
        self.await_ok = f.is_async;
        self.await_why = if f.name.starts_with("__on_") {
            "`await` is not allowed in an actor handler: a handler is an ordinary synchronous body (Document 12 §11.5); `spawn` an async task or send a message instead".to_string()
        } else {
            format!("`await` can only be used inside an `async fn` (Document 12 §11.4), and `{}` is not `async`", f.name)
        };
        self.cur_async_fn = async_key.clone();
        if let Some(k) = &async_key {
            self.future_info.entry(k.clone()).or_default();
        }
        // Phase 9: `?`/`return` inside this body propagate to this
        // function's declared return type (Document 11 §2/§4).
        self.prop_targets.push(PropTarget::FnRet(expected_ret.clone().unwrap_or(Ty::Unit)));
        let saved_gen = std::mem::replace(&mut self.cur_gen, gen_item.clone());
        if gen_item.is_some() {
            // a generator body produces items with `yield`; it has no value of its own
            let bt = self.check_block(body, &mut env, None, &f.name);
            if let Some(t) = bt {
                if t != Ty::Unit && t != Ty::Never {
                    self.errors.push(TypeError {
                        message: format!("generator function `{}`: the body ends with a value of type `{}`; a generator's items are produced with `yield` (end the last expression with `;`)", f.name, t),
                        context: f.name.clone(),
                    });
                }
            }
        } else {
            self.check_block(body, &mut env, expected_ret.as_ref(), &f.name);
        }
        self.cur_gen = saved_gen;
        self.prop_targets.pop();
        self.await_ok = saved_await.0;
        self.await_why = saved_await.1;
        self.cur_async_fn = saved_await.2;
        self.self_type = saved_self_type;
    }

    fn check_block(&mut self, block: &Block, env: &mut Env, expected_tail: Option<&Ty>, ctx: &str) -> Option<Ty> {
        env.push();
        for stmt in &block.stmts {
            self.check_stmt(stmt, env, ctx);
        }
        let result = if let Some(tail) = &block.tail {
            Some(self.check_expr(tail, expected_tail, env, ctx))
        } else if block_diverges(block) {
            // Phase 9: a block that can't fall through has type `!`
            // (Document 5 §2.5), not `()`.
            Some(Ty::Never)
        } else {
            None
        };
        env.pop();
        result
    }

    /// Phase 11c C1 (Document 3 `let`/`mut`): assigning to (a part of) a
    /// binding that is not declared `mut` is an error. The one exception is
    /// the FIRST assignment of a deferred `let x: T;` (a plain `x = v` on a
    /// path where it is not yet initialised, outside any loop/closure that
    /// does not also contain the declaration).
    fn check_assign_mutability(&mut self, op: AssignOp, lhs: &Expr, env: &mut Env, ctx: &str) {
        let mut root: &Expr = lhs;
        let mut whole = true;
        loop {
            match root {
                Expr::Paren(i) => root = i,
                Expr::Field { expr, .. } | Expr::Index { expr, .. } => {
                    whole = false;
                    root = expr
                }
                _ => break,
            }
        }
        let Expr::Ident(n) = root else { return };
        if !env.is_immut(n) {
            return;
        }
        // writing through a lock guard held in an immutable binding: the lock is the permission, the guard
        // binding itself is never reassigned
        if !whole && env.get(n).map(|t| crate::locks::is_guard(&t)).unwrap_or(false) {
            return;
        }
        // writing through a reference / raw pointer held in an immutable binding
        if !whole && matches!(env.get(n), Some(Ty::Ref(..)) | Some(Ty::RawPtr(..))) {
            return;
        }
        if whole && op == AssignOp::Eq {
            match env.first_assign(n) {
                Ok(()) => return,
                Err(true) => {
                    self.errors.push(TypeError {
                        message: format!("cannot assign to `{}` inside a loop or closure: it is an immutable binding initialised outside it (declare it with `let mut {}`)", n, n),
                        context: ctx.into(),
                    });
                    return;
                }
                Err(false) => {}
            }
        }
        self.errors.push(TypeError {
            message: format!("cannot assign to `{}` twice: it is not declared `mut` (declare it with `let mut {}`; Document 3 `let`)", n, n),
            context: ctx.into(),
        });
    }

    fn check_stmt(&mut self, stmt: &Stmt, env: &mut Env, ctx: &str) {
        match stmt {
            Stmt::Let { pattern, ty, value, mutable } => {
                let expected = ty.as_ref().map(|t| self.resolve_type_full(t, ctx));
                let inferred = match value {
                    Some(v) => Some(self.check_expr(v, expected.as_ref(), env, ctx)),
                    None => None,
                };
                // Rule 1: explicit annotation wins -- if both an
                // annotation and a value are present, the binding's
                // type is the annotation (already checked-against
                // above); if only a value is present, use its inferred
                // type; if neither, this is an error (nothing to infer
                // from) -- Document 5 doesn't show a bare `let x;` with
                // no type and no value anywhere, so this is treated as
                // an ambiguity error per rule 6's spirit rather than
                // inventing a default.
                let final_ty = match (expected, inferred) {
                    (Some(t), _) => t,
                    (None, Some(t)) => t,
                    (None, None) => {
                        self.errors.push(TypeError {
                            message: "cannot infer type: no annotation and no initializer".into(),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                };
                if let Pattern::Ident(name) = pattern {
                    env.insert(name.clone(), final_ty);
                    if *mutable {
                        env.mark_mut(name);
                    } else if value.is_none() {
                        env.mark_deferred(name);
                    }
                } else if let Pattern::Mut(name) = pattern {
                    env.insert(name.clone(), final_ty);
                    env.mark_mut(name);
                } else {
                    // Phase 10: destructuring `let (a, b) = pair;`
                    // (Document 5 §3.2, Document 10 §3.3) -- reuse the
                    // match-arm binder so tuple/tuple-struct patterns
                    // distribute their field types.
                    self.bind_pattern(pattern, &final_ty, env, false);
                }
                // Other pattern shapes (tuple/array/tuple-struct
                // destructuring) would need per-field type distribution;
                // Phase 3 scope is the core type system, not full
                // pattern-type distribution -- flagged as a known gap
                // rather than silently mishandled (bindings introduced
                // by a destructuring `let` simply aren't added to `env`
                // yet, so using them later would report "undefined
                // variable" rather than a wrong type -- a safe failure
                // mode, not a silent wrong answer).
            }
            Stmt::Expr(e) => {
                self.check_expr(e, None, env, ctx);
            }
            Stmt::Return(inner) => {
                // Phase 9: checked against the enclosing function's
                // declared return type (Phase 8 only walked the value).
                self.check_return(inner.as_ref(), env, ctx);
            }
            Stmt::Yield(e) => {
                self.check_yield(e, env, ctx);
            }
            Stmt::Break { label, value } => {
                let target = self.find_loop_frame(label, ctx);
                let bty = value.as_ref().map(|e| self.check_expr(e, None, env, ctx));
                if let (Some(idx), Some(ty)) = (target, bty) {
                    if self.loop_frames[idx].collects_breaks {
                        self.loop_frames[idx].break_types.push(ty);
                    }
                }
            }
            Stmt::Continue { label } => {
                self.find_loop_frame(label, ctx);
            }
            Stmt::TargetBlock(_, block) => {
                // Document 2 §8's `#target(native|wasm|all) { .. }`
                // directive blocks weren't walked into at all before
                // (an orthogonal, incidental gap noticed and fixed
                // here alongside Phase 8's control-flow work, since
                // it's the same match arm and a one-line fix -- not
                // itself Phase 8 scope, called out separately in
                // PROGRESS.md rather than silently folded in).
                self.check_block(block, env, None, ctx);
            }
            Stmt::Item(_) => {
                // Nested item declarations (a `fn`/`struct`/etc.
                // declared inside a block) still aren't registered or
                // checked -- would need a real nested-registration
                // pass, out of scope here, unchanged from before.
            }
        }
    }

    /// Document 9 §3.5: resolves a `break`/`continue`'s optional label
    /// to the index of its target frame in `loop_frames` (searching the
    /// whole stack, not just the innermost entry, so a label naming an
    /// OUTER loop from inside a nested one still resolves correctly);
    /// `None` label targets the innermost frame unconditionally.
    /// Reports an error (label doesn't name any enclosing loop; or bare
    /// `break`/`continue` with no enclosing loop at all) and returns
    /// `None` when nothing valid is found.
    fn find_loop_frame(&mut self, label: &Option<String>, ctx: &str) -> Option<usize> {
        match label {
            Some(name) => {
                let found = self.loop_frames.iter().rposition(|f| f.label.as_deref() == Some(name.as_str()));
                if found.is_none() {
                    self.errors.push(TypeError {
                        message: format!(
                            "label `'{}'` does not name an enclosing loop (Document 9 §3.5)",
                            name
                        ),
                        context: ctx.into(),
                    });
                }
                found
            }
            None => {
                if self.loop_frames.is_empty() {
                    self.errors.push(TypeError {
                        message: "`break`/`continue` outside of any loop".into(),
                        context: ctx.into(),
                    });
                    None
                } else {
                    Some(self.loop_frames.len() - 1)
                }
            }
        }
    }

    /// Bidirectional check: if `expected` is `Some`, verify the
    /// expression's type is compatible with it (Document 5 rule 1/3);
    /// if `None`, infer a type from the expression alone (defaulting
    /// per rule 2 where relevant). Always returns *some* `Ty` so
    /// callers can keep walking, even after recording an error — errors
    /// are accumulated in `self.errors`, not used to abort the whole
    /// pass, consistent with the error-recovery philosophy carried
    /// through every phase so far.
    /// Bidirectional check, entry point: computes the expression's
    /// actual type via `check_expr_inner`, then performs ONE final,
    /// uniform compatibility check against `expected` here — applying
    /// to every expression kind, not just the ones whose inner logic
    /// happened to check it themselves. This was added after tracing a
    /// real gap: `check_expr_inner`'s `Array`/`Tuple` branches only used
    /// `expected` as a soft hint to guide *element* inference, never
    /// verifying the *whole* result actually matched afterward -- so
    /// `let x: [i32] = [1.5];` would have silently produced
    /// `Array(F64)` (the float literal defaulting per rule 2 since
    /// `i32` isn't a float type) with no error at all, even though `x`
    /// is declared `[i32]`. Rather than add a `check_compatible` call
    /// to every individual branch that needed one, this wraps all of
    /// them once, at the single point every branch already funnels
    /// through.
    fn check_expr(&mut self, expr: &Expr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        // Phase 11b-2: an expected type that is a still-unknown inference variable gives
        // the expression no context (rule 3); the variable is then bound to what the
        // expression turns out to be (e.g. `s.push(1)` fixes `Stack<?0>` to `Stack<i32>`).
        let expected_z: Option<Ty> = expected.map(|e| self.zonk(e));
        let inner_expected: Option<&Ty> = match &expected_z {
            Some(Ty::Infer(_)) => None,
            other => other.as_ref(),
        };
        let actual0 = self.check_expr_inner(expr, inner_expected, env, ctx);
        let actual = self.zonk(&actual0);
        self.expr_types.insert(expr as *const Expr as usize, actual.clone());
        if let Some(exp) = &expected_z {
            if actual != Ty::Never && (ty_has_infer(exp) || ty_has_infer(&actual)) && self.unify_ty(&actual, exp) {
                return self.zonk(&actual);
            }
        }
        // Phase 11c C5: `Box<T>` -> `Box<dyn Trait>`, `&T` -> `&dyn Trait`, `&Box<dyn Trait>` -> `&dyn Trait`
        if let Some(exp) = &expected_z {
            if actual != Ty::Never && self.dyn_coercible(&actual, exp) {
                self.dyn_coercions.insert(expr as *const Expr as usize, (actual.clone(), exp.clone()));
                return exp.clone();
            }
        }
        let expected: Option<&Ty> = expected_z.as_ref();
        // Only numeric literals and `null` are excluded from this
        // blanket check -- `check_literal`'s `Int`/`IntHex`/`IntOct`/
        // `IntBin`/`Float` arms already adopt-or-default against
        // `expected` per rules 2/3 (so `actual` already equals
        // `expected` whenever that's even possible), and `Null` reports
        // its own specific, clearer error when incompatible. Running the
        // generic check again for those would double-report the same
        // mismatch a second time with a less specific message.
        //
        // `Str`/`RawStr`/`Char`/`Bool` were WRONGLY included in this
        // exclusion in an earlier version of this fix (blanket-excluding
        // all of `Expr::Literal(_)`) -- `check_literal`'s arms for those
        // never compare against `expected` at all, they just return a
        // fixed type unconditionally. That meant `let x: bool = "hi";`
        // or a `dyn`-dispatched call passing `true` where `f64` was
        // expected would have silently type-checked. Caught by hand-
        // tracing this phase's own dyn-dispatch arg-type test before
        // trusting it, not by a later CI failure.
        let self_checking_literal = matches!(expr, Expr::Literal(
            Literal::Int(_) | Literal::IntHex(_) | Literal::IntOct(_)
            | Literal::IntBin(_) | Literal::Float(_) | Literal::Null
        ));
        if !self_checking_literal {
            self.check_compatible(&actual, expected, ctx);
        } else {
            // Phase 9 fix of a latent Phase 3 hole: the exemption above
            // assumes `check_literal` already adopted `expected`, which
            // is only true when `expected` is numeric (int literals
            // adopt any numeric type, float literals any float type).
            // For a NON-numeric expected type (`let s: String = 5;`,
            // `Err(5)` against `Result<_, IoError>`), `check_literal`
            // just returns `i32`/`f64` and nothing ever reported the
            // mismatch. `Ty::TypeParam` stays exempt: an unannotated
            // generic struct literal legitimately passes its field's
            // placeholder type as `expected` (see `check_struct_lit`).
            let literal_mismatch = match (expr, expected) {
                (Expr::Literal(Literal::Int(_) | Literal::IntHex(_) | Literal::IntOct(_) | Literal::IntBin(_)), Some(t)) => {
                    !matches!(t, Ty::TypeParam(_)) && !ty_is_numeric(t)
                }
                (Expr::Literal(Literal::Float(_)), Some(t)) => {
                    !matches!(t, Ty::TypeParam(_)) && !ty_is_float(t)
                }
                _ => false,
            };
            if literal_mismatch {
                self.check_compatible(&actual, expected, ctx);
            }
        }
        actual
    }

    fn check_expr_inner(&mut self, expr: &Expr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        match expr {
            Expr::Literal(lit) => self.check_literal(lit, expected, ctx),

            Expr::TurbofishPath { path, gens } => {
                // `f::<T>` as a function VALUE (Doc 23 §17.2): a generic function instance is a
                // named function value after monomorphization. Every type parameter must be given.
                let shape = if path.len() == 1 && gens.len() == 1 { self.functions.get(&path[0]).cloned() } else { None };
                let Some(shape) = shape.filter(|s| !s.generics.is_empty()) else {
                    self.errors.push(TypeError {
                        message: format!("a generic path `{}::<..>` can only name a generic function (as a call or as a function value)", path.join("::")),
                        context: ctx.into(),
                    });
                    return Ty::Unit;
                };
                let name = &path[0];
                let tparam_names: Vec<String> = shape.generics.iter()
                    .map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() })
                    .collect();
                let targs = &gens[0].1;
                if targs.len() != tparam_names.len() {
                    self.errors.push(TypeError {
                        message: format!("`{}::<..>` used as a function value needs all {} type argument(s) written out, found {}", name, tparam_names.len(), targs.len()),
                        context: ctx.into(),
                    });
                    return Ty::Unit;
                }
                let mut subst: HashMap<String, Ty> = HashMap::new();
                for (pn, ta) in tparam_names.iter().zip(targs.iter()) {
                    subst.insert(pn.clone(), resolve_targ(ta));
                }
                for (param_name, trait_names) in &shape.bounds {
                    if let Some(concrete) = subst.get(param_name).cloned() {
                        for tn in trait_names.iter().filter(|n| !(n.as_str() == "Into" && !self.traits.contains_key("Into"))) {
                            let ok = match &concrete {
                                Ty::Named(n) if self.cur_tparams.contains(n) => self.cur_bounds.iter().any(|(p, bs)| p == n && bs.contains(tn)),
                                _ => self.satisfies_bound(&concrete, tn),
                            };
                            if !ok {
                                self.errors.push(TypeError {
                                    message: format!("type `{}` does not satisfy bound `{}` required for generic parameter `{}` of `{}` (Document 8 §2/§3)", concrete, tn, param_name, name),
                                    context: ctx.into(),
                                });
                            }
                        }
                    }
                }
                let tys: Vec<Ty> = tparam_names.iter().filter_map(|n| subst.get(n).cloned()).collect();
                if tys.iter().all(|t| !self.mentions_tparam(t)) {
                    self.instances.insert(expr as *const Expr as usize, (name.clone(), tys));
                }
                Ty::Fn(
                    shape.params.iter().map(|p| substitute_type_params(p, &subst)).collect(),
                    Box::new(substitute_type_params(&shape.ret, &subst)),
                )
            }

            Expr::Ident(name) => {
                // Phase 9: `None` (Document 11 §1.2) is a keyword, so it
                // can never be a local variable -- it is always the
                // built-in `Option` variant.
                if name.as_str() == "None" {
                    return self.check_variant_ctor("None", &[], expected, env, ctx);
                }
                if let Some(t) = env.get(name) {
                    let t = t.clone();
                    self.zonk(&t)
                } else if let Some(t) = self.globals.get(name) {
                    t.clone()
                } else if self.cur_const_params.contains(name) {
                    Ty::Usize // a const generic parameter used as a value (Doc 8 §8)
                } else if let Some(shape) = self.functions.get(name).cloned() {
                    // Document 10 §5.1 / §9.5: a named function used as a value has the
                    // function type `fn(A, B) -> R`.
                    if !shape.generics.is_empty() {
                        self.errors.push(TypeError {
                            message: format!("generic function `{}` cannot be used as a value: call it, or wrap it in a closure that fixes its type arguments", name),
                            context: ctx.into(),
                        });
                        self.saw_unresolved = true;
                        expected.cloned().unwrap_or(Ty::Unit)
                    } else {
                        Ty::Fn(shape.params.clone(), Box::new(shape.ret.clone()))
                    }
                } else {
                    self.errors.push(TypeError {
                        message: if name == "self" {
                            "`self` is only available inside a method or an actor `on` handler (Document 12 §11.5)".to_string()
                        } else {
                            format!("undefined variable `{}`", name)
                        },
                        context: ctx.into(),
                    });
                    // Already reported; don't let a downstream `?` pile a
                    // second, derived error on top of this one.
                    self.saw_unresolved = true;
                    expected.cloned().unwrap_or(Ty::Unit)
                }
            }

            Expr::Path(path) => {
                // Two-segment path (`EnumName::Variant`) against a known
                // enum, with no call parens -- must be a unit variant
                // (Document 7 §3.1). This is what actually makes the
                // enum registry (`self.enums`) a real consumer of
                // Document 7's data-shape information, not just a
                // write-only registry -- see the module-level note on
                // why this was added rather than left unused.
                if let [enum_name, variant_name] = path.as_slice() {
                    if let Some(shape) = self.enums.get(enum_name) {
                        match shape.variants.iter().find(|(n, _)| n == variant_name) {
                            Some((_, data)) if data.is_empty() && !shape.generics.is_empty() => {
                                if let Some(en) = self.inst_of(expected, enum_name) {
                                    self.inst_names.insert(expr as *const Expr as usize, en.clone());
                                    return Ty::Named(en);
                                }
                                return match expected {
                                    Some(Ty::Generic(xn, xa)) if xn == enum_name && xa.len() == shape.generics.len() => {
                                        let full = expected.cloned().unwrap();
                                        if !format!("{:?}", full).contains("TypeParam") && !self.cur_tparams.iter().any(|p| format!("{}", full).split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|tok| tok == p)) {
                                            self.type_paths.insert(expr as *const Expr as usize, full.clone());
                                        }
                                        full
                                    }
                                    _ => {
                                        let msg = format!("cannot infer the type arguments of `{}::{}`; add a type annotation (Document 5 rule 6)", enum_name, variant_name);
                                        let ngen = shape.generics.len();
                                        let vars: Vec<GenericArg> = (0..ngen).map(|_| GenericArg::Type(self.fresh_var(msg.clone(), ctx))).collect();
                                        let full = Ty::Generic(enum_name.clone(), vars);
                                        self.type_paths.insert(expr as *const Expr as usize, full.clone());
                                        full
                                    }
                                };
                            }
                            Some((_, data)) if data.is_empty() => return Ty::Named(enum_name.clone()),
                            Some((_, _)) => {
                                self.errors.push(TypeError {
                                    message: format!(
                                        "enum variant `{}::{}` carries data and must be called with arguments",
                                        enum_name, variant_name
                                    ),
                                    context: ctx.into(),
                                });
                                return Ty::Named(enum_name.clone());
                            }
                            None => {
                                self.errors.push(TypeError {
                                    message: self.no_variant_message(enum_name, variant_name),
                                    context: ctx.into(),
                                });
                                return Ty::Named(enum_name.clone());
                            }
                        }
                    }
                }
                self.saw_unresolved = true;
                expected.cloned().unwrap_or(Ty::Unit) // module/struct-assoc paths: Phase 4+ resolves these fully
            }

            Expr::Paren(inner) => self.check_expr(inner, expected, env, ctx),

            Expr::Array(items) => {
                let elem_expected = match expected {
                    Some(Ty::Array(inner)) | Some(Ty::Fixed(inner, _)) | Some(Ty::SymFixed(inner, _)) => Some((**inner).clone()),
                    _ => None,
                };
                // Expected `[T; N]` with `N` a const parameter: the literal fixes `N` to its length.
                let fixed_len = match expected {
                    Some(Ty::Fixed(_, n)) => Some(*n),
                    Some(Ty::SymFixed(..)) => Some(items.len() as u64),
                    _ => None,
                };
                if let Some(n) = fixed_len {
                    if items.len() as u64 != n {
                        self.errors.push(TypeError {
                            message: format!("array literal has {} element(s) but the type requires {}", items.len(), n),
                            context: ctx.into(),
                        });
                    }
                }
                if items.is_empty() {
                    // Document 5 §4 rule 6, §7's own explicit example:
                    // `let empty = [];` with no further usage is a
                    // compile error requiring an explicit annotation,
                    // not a silent default to `[i32]`.
                    match elem_expected {
                        Some(t) => match fixed_len {
                            Some(n) => Ty::Fixed(Box::new(t), n),
                            None => Ty::Array(Box::new(t)),
                        },
                        None => {
                            // Rule 6 for `[]` is judged at the literal itself (the Phase 3
                            // reading, pinned by tests/types_doc5.rs); later-use inference
                            // (Phase 11b-2) applies to generic type parameters only.
                            self.errors.push(TypeError {
                                message: "cannot infer type of empty array literal `[]` -- add an explicit type annotation".into(),
                                context: ctx.into(),
                            });
                            Ty::Array(Box::new(Ty::Unit))
                        }
                    }
                } else {
                    let first = self.check_expr(&items[0], elem_expected.as_ref(), env, ctx);
                    for item in &items[1..] {
                        let t = self.check_expr(item, Some(&first), env, ctx);
                        if t != first {
                            self.errors.push(TypeError {
                                message: format!("array element type mismatch: expected `{}`, found `{}`", first, t),
                                context: ctx.into(),
                            });
                        }
                    }
                    match fixed_len {
                        Some(n) => Ty::Fixed(Box::new(first), n),
                        None => Ty::Array(Box::new(first)),
                    }
                }
            }

            Expr::ArrayRepeat(elem, len) => {
                let elem_expected = match expected {
                    Some(Ty::Array(i)) | Some(Ty::Fixed(i, _)) | Some(Ty::SymFixed(i, _)) => Some((**i).clone()),
                    _ => None,
                };
                let et = self.check_expr(elem, elem_expected.as_ref(), env, ctx);
                if !self.is_copy_ty(&et) {
                    self.errors.push(TypeError {
                        message: format!("`[x; N]` repeats its element by copying it, so the element type must be `copy`; `{}` is not (Doc 8 §8, Doc 6 §1)", et),
                        context: ctx.into(),
                    });
                }
                let consts = CONSTS.with(|c| c.borrow().clone());
                // Like an array literal, against an unsized `[T]` expectation it is an unsized value.
                let unsized_expected = matches!(expected, Some(Ty::Array(_)));
                match eval_const_int(len, &consts) {
                    Some(n) if (0..=u32::MAX as i128).contains(&n) && unsized_expected => { let _ = n; Ty::Array(Box::new(et)) }
                    Some(n) if (0..=u32::MAX as i128).contains(&n) => Ty::Fixed(Box::new(et), n as u64),
                    Some(n) => {
                        self.errors.push(TypeError {
                            message: format!("array length {} is out of range for `[x; N]`", n),
                            context: ctx.into(),
                        });
                        Ty::Fixed(Box::new(et), 0)
                    }
                    None => {
                        let idents = const_expr_idents(len);
                        if const_shaped(len) && !idents.is_empty() && idents.iter().all(|i| self.cur_const_params.contains(i)) {
                            Ty::SymFixed(Box::new(et), len.clone())
                        } else {
                            self.errors.push(TypeError {
                                message: format!(
                                    "the length of `[x; N]` must be a compile-time constant (an integer literal, a `const` item, or a const generic parameter, possibly combined with arithmetic); `{}` is not (Doc 8 §8)",
                                    if const_shaped(len) { const_expr_str(len) } else { "this expression".to_string() }
                                ),
                                context: ctx.into(),
                            });
                            Ty::Fixed(Box::new(et), 0)
                        }
                    }
                }
            }

            Expr::Tuple(items) if items.is_empty() => {
                // `()` is the unit VALUE (Document 5 §2.5). It parses as
                // an empty tuple expression, but its type is `Ty::Unit`,
                // not `Ty::Tuple(vec![])` -- otherwise `Ok(())` could never
                // satisfy `Result<(), E>` (Document 11 §5's own example).
                Ty::Unit
            }

            Expr::Tuple(items) => {
                let expected_elems: Vec<Option<Ty>> = match expected {
                    Some(Ty::Tuple(ts)) if ts.len() == items.len() => ts.iter().cloned().map(Some).collect(),
                    _ => vec![None; items.len()],
                };
                let tys = items.iter().zip(expected_elems)
                    .map(|(it, exp)| self.check_expr(it, exp.as_ref(), env, ctx))
                    .collect();
                Ty::Tuple(tys)
            }

            Expr::StructLit { name, fields, spread } => {
                if let Some(en) = self.inst_of(expected, name) {
                    self.inst_names.insert(expr as *const Expr as usize, en.clone());
                    return self.check_struct_lit(&en, fields, spread.is_some(), expected, env, ctx);
                }
                self.check_struct_lit(name, fields, spread.is_some(), expected, env, ctx)
            }

            Expr::If(if_expr) => self.check_if(if_expr, expected, env, ctx),

            Expr::Match(match_expr) => self.check_match(match_expr, expected, env, ctx),

            Expr::Block(b) => self.check_block(b, env, expected, ctx).unwrap_or(Ty::Unit),

            Expr::Unsafe(b) => {
                self.unsafe_depth += 1;
                let t = self.check_block(b, env, expected, ctx).unwrap_or(Ty::Unit);
                self.unsafe_depth -= 1;
                t
            }

            Expr::Volatile(inner) => {
                // Phase 13 M6, Document 23 §17.17: `volatile *p`
                let t = self.check_expr(inner, None, env, ctx);
                match t {
                    Ty::RawPtr(_, pointee) => {
                        if self.unsafe_depth == 0 {
                            self.errors.push(TypeError {
                                message: "a `volatile` access is only allowed inside an `unsafe` block (Document 23 §17.17)".into(),
                                context: ctx.into(),
                            });
                        }
                        let scalar = matches!(
                            *pointee,
                            Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Usize | Ty::F32 | Ty::F64 | Ty::Bool | Ty::Char | Ty::RawPtr(..)
                        );
                        // Register 72 (Phase 14 M0): a pointee that is still a generic parameter is judged after
                        // monomorphisation (the final check sees the concrete instantiation).
                        let deferred = !self.final_pass && match &*pointee { Ty::TypeParam(_) => true, Ty::Named(n) => self.cur_tparams.contains(n), _ => false };
                        if !scalar && !deferred {
                            let inst = if self.final_pass && ctx.contains('$') { format!(" (in the instantiation `{}`)", ctx) } else { String::new() };
                            self.errors.push(TypeError {
                                message: format!("`volatile` works on scalar types (`bool`, `char`, integers, floats, raw pointers), not `{}`{}; read or write the fields or elements one by one (Document 23 §17.17)", pointee, inst),
                                context: ctx.into(),
                            });
                        }
                        *pointee
                    }
                    Ty::Never => Ty::Never,
                    other => {
                        self.errors.push(TypeError {
                            message: format!("`volatile` needs a raw pointer (`*const T` or `*mut T`), found `{}`; it is written `volatile *p` (Document 23 §17.17)", other),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                }
            }

            Expr::Deref(inner) => {
                let t = self.check_expr(inner, None, env, ctx);
                match t {
                    Ty::RawPtr(_, pointee) => {
                        if self.unsafe_depth == 0 {
                            self.errors.push(TypeError {
                                message: "dereferencing a raw pointer is only allowed inside an `unsafe` block (Document 23 §17.9)".into(),
                                context: ctx.into(),
                            });
                        }
                        *pointee
                    }
                    Ty::Generic(ref n, ref a) if (matches!(n.as_str(), "Box" | "Rc" | "Arc") || crate::locks::is_guard_generic(n)) && !a.is_empty() => match &a[0] {
                        GenericArg::Type(inner) => inner.clone(),
                        _ => Ty::Unit,
                    },
                    ref other @ Ty::Generic(ref n, _) if crate::locks::is_lock_generic(n) => {
                        self.errors.push(TypeError {
                            message: format!("cannot dereference `{}`: the protected value is only reachable through a guard; call `{}` first (Document 14 §9.5)", other, if n == "Mutex" { "lock()" } else { "read() or write()" }),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                    other => {
                        self.errors.push(TypeError {
                            message: format!("cannot dereference a value of type `{}`: prefix `*` needs a raw pointer `*const T` / `*mut T` (Document 23 §17.9)", other),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                }
            }

            Expr::Unary { op, expr: inner } => {
                let t = self.check_expr(inner, expected, env, ctx);
                match op {
                    UnaryOp::Not => {
                        if t != Ty::Bool {
                            self.errors.push(TypeError {
                                message: format!("`!` requires `bool`, found `{}`", t),
                                context: ctx.into(),
                            });
                        }
                        Ty::Bool
                    }
                    UnaryOp::Neg => {
                        if !ty_is_numeric(&t) {
                            self.errors.push(TypeError {
                                message: format!("unary `-` requires a numeric type, found `{}`", t),
                                context: ctx.into(),
                            });
                        }
                        t
                    }
                    UnaryOp::BitNot => t,
                }
            }

            Expr::Binary { op, lhs, rhs } => self.check_binary_expected(*op, lhs, rhs, expected, env, ctx),

            Expr::Assign { op, lhs, rhs } => {
                let lt = self.check_expr(lhs, None, env, ctx);
                self.check_assign_mutability(*op, lhs, env, ctx);
                {
                    let mut l: &Expr = lhs;
                    while let Expr::Paren(i) = l {
                        l = i;
                    }
                    if let Expr::Deref(p) = l {
                        if let Some(Ty::RawPtr(false, _)) = self.expr_types.get(&(p.as_ref() as *const Expr as usize)) {
                            self.errors.push(TypeError {
                                message: "cannot assign through a `*const T` pointer; only `*mut T` is writable (Document 23 §17.9)".into(),
                                context: ctx.into(),
                            });
                        }
                    }
                    if let Expr::Volatile(p) = l {
                        if let Some(Ty::RawPtr(false, _)) = self.expr_types.get(&(p.as_ref() as *const Expr as usize)) {
                            self.errors.push(TypeError {
                                message: "cannot write through a `*const T` pointer with `volatile`; only `*mut T` is writable (Document 23 §17.17)".into(),
                                context: ctx.into(),
                            });
                        }
                        if *op != AssignOp::Eq {
                            self.errors.push(TypeError {
                                message: "compound assignment (`volatile *p += 1`) is not allowed: it would be a hidden read and write; read with `let v = volatile *p;` and write with `volatile *p = v + 1;` explicitly (Document 23 §17.17)".into(),
                                context: ctx.into(),
                            });
                        }
                    }
                }
                if self.expr_through_read_guard(lhs) {
                    self.errors.push(TypeError {
                        message: "cannot assign through a read guard: `RwLock::read` gives shared access only; take `write()` to change the value (Document 14 §9.5)".into(),
                        context: ctx.into(),
                    });
                }
                if self.expr_through_shared(lhs) {
                    self.errors.push(TypeError {
                        message: "cannot assign through an `Rc`/`Arc`: it gives shared, immutable access (interior mutation needs `Atomic`/`Mutex`, Document 12/14; Document 6 §6)".into(),
                        context: ctx.into(),
                    });
                }
                self.check_expr(rhs, Some(&lt), env, ctx);
                Ty::Unit
            }

            Expr::Cast { expr: inner, ty } => {
                // Document 4 §6 / Document 5 §6: `as` is the explicit
                // escape hatch from the no-implicit-coercion rule --
                // Phase 3 doesn't validate which primitive-to-primitive
                // casts are semantically legal (that's a Document 4 §6
                // detail beyond this phase's core-type-system scope),
                // only that `as` itself always type-checks to its
                // target type regardless of the source expression's type.
                let src = self.check_expr(inner, None, env, ctx);
                let dst = self.resolve_type_full(ty, ctx);
                self.check_pointer_cast(&src, &dst, ctx);
                dst
            }

            Expr::Range { lo, hi, .. } => {
                // `1..n` with a bare literal start takes its type from the other
                // bound (`n: usize` makes the whole range `usize`), Document 5 rule 3.
                let lo_is_literal = matches!(lo.as_ref(), Expr::Literal(Literal::Int(_)));
                if lo_is_literal && expected.is_none() {
                    let ht = self.check_expr(hi, None, env, ctx);
                    self.check_expr(lo, Some(&ht), env, ctx);
                    return ht;
                }
                let lt = self.check_expr(lo, expected, env, ctx);
                self.check_expr(hi, Some(&lt), env, ctx);
                lt
            }

            Expr::Propagate(inner) => self.check_propagate(inner, expected, env, ctx),

            Expr::Field { expr: inner, name } => {
                let t = peel_box(self.check_expr(inner, None, env, ctx));
                if let Ty::Generic(n, _) = &t {
                    if crate::locks::is_lock_generic(n) && !self.structs.contains_key(n.as_str()) {
                        self.errors.push(TypeError {
                            message: format!("cannot read field `{}` of `{}`: the protected value is only reachable through a guard; call `{}` first (Document 14 §9.5)", name, t, if n == "Mutex" { "lock()" } else { "read() or write()" }),
                            context: ctx.into(),
                        });
                        return Ty::Unit;
                    }
                }
                self.field_type(&t, name, ctx)
            }

            Expr::Index { expr: inner, index } => {
                let t = strip_refs(self.check_expr(inner, None, env, ctx));
                let mut idx_inner: &Expr = index;
                while let Expr::Paren(i) = idx_inner {
                    idx_inner = i;
                }
                let is_range = matches!(idx_inner, Expr::Range { .. });
                if is_range {
                    self.check_expr(index, None, env, ctx);
                } else {
                    // Any integer type may index (Document 5 gives no index type; codegen converts).
                    self.check_expr(index, None, env, ctx);
                }
                match t {
                    // `a[lo..hi]` is the unsized slice place `[T]` (Document 5
                    // §3.1's `&list[1..3]`); `a[i]` is one element.
                    Ty::Array(elem) | Ty::Fixed(elem, _) | Ty::SymFixed(elem, _) if is_range => Ty::Array(elem),
                    Ty::Array(elem) | Ty::Fixed(elem, _) | Ty::SymFixed(elem, _) => *elem,
                    Ty::RawPtr(..) => {
                        self.errors.push(TypeError {
                            message: format!("indexing a raw pointer is {} (not yet supported by codegen -- decided with the library that needs it)", "not supported"),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                    other => {
                        self.errors.push(TypeError {
                            message: format!("cannot index into type `{}`", other),
                            context: ctx.into(),
                        });
                        Ty::Unit
                    }
                }
            }

            Expr::Call { callee, args } => {
                // Phase 9 (Document 11): the built-in variant constructors
                // and the error-handling intrinsics. `Ok`/`Err`/`Some` are
                // keywords and always mean the built-in variants;
                // `panic`/`assert`/`ensure` yield to a user-declared
                // function of the same name (they are ordinary prelude
                // names, not reserved by the grammar).
                if let Expr::Path(segs) = callee.as_ref() {
                    // Document 6 §9.9 rule 4: `Drop::drop(..)` and `Type::drop(..)` are explicit destructor calls
                    if segs.len() == 2 && segs[1] == "drop" && (segs[0] == "Drop" || self.has_drop_impl_named(&segs[0])) {
                        self.errors.push(TypeError {
                            message: format!("explicit destructor calls are not allowed (`{}::drop(..)`); use `drop(x)` (Document 6 §9.9, rule 4)", segs[0]),
                            context: ctx.into(),
                        });
                        for a in args {
                            self.check_expr(&a.value, None, env, ctx);
                        }
                        return Ty::Unit;
                    }
                    if segs.len() == 2 && segs[0] == "thread" && segs[1] == "spawnOS" {
                        if args.len() != 1 {
                            self.errors.push(TypeError { message: format!("`thread::spawnOS` takes exactly one argument (a closure), found {}", args.len()), context: ctx.into() });
                            return Ty::Generic("JoinHandle".into(), vec![GenericArg::Type(Ty::Unit)]);
                        }
                        if self.no_os_threads {
                            self.errors.push(TypeError { message: "`thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)".to_string(), context: ctx.into() });
                        }
                        return self.check_task_spawn(&args[0].value, "thread::spawnOS", env, ctx);
                    }
                }
                if let Expr::Ident(name) = callee.as_ref() {
                    match name.as_str() {
                        "__await_yield" | "__await_sleep" | "__await_host" if self.cur_async_fn.is_some() && !self.functions.contains_key(name.as_str()) => {
                            if name == "__await_sleep" || name == "__await_host" {
                                let want = if name == "__await_host" { Ty::U32 } else { Ty::U64 };
                                for a in args {
                                    self.check_expr(&a.value, Some(&want), env, ctx);
                                }
                            }
                            return Ty::Unit;
                        }
                        "__actor_new" if !self.functions.contains_key("__actor_new") && args.len() == 2 => {
                            let st_t = self.check_expr(&args[0].value, None, env, ctx);
                            let st_t = self.zonk(&st_t);
                            let actor = match &st_t {
                                Ty::Named(n) if n.starts_with("__ActorState_") => n["__ActorState_".len()..].to_string(),
                                _ => {
                                    self.errors.push(TypeError { message: "internal: `__actor_new` needs an actor state".into(), context: ctx.into() });
                                    return Ty::Unit;
                                }
                            };
                            if let Some(why) = self.not_send_reason(&st_t) {
                                self.errors.push(TypeError { message: format!("the state of actor `{}` must be `Send` (it moves between worker threads): {}", actor, why.replace("__ActorState_", "")), context: ctx.into() });
                            }
                            if let Some(why) = self.not_send_reason(&Ty::Named(actor.clone())) {
                                // Name the offending handler: "the message `go(..)` of actor `A` ...".
                                let variants = self.enums.get(&actor).map(|e| e.variants.clone()).unwrap_or_default();
                                let bad = variants.iter().find(|(_, tys)| tys.iter().any(|t| self.not_send_reason(t).is_some())).map(|(n, _)| n.clone());
                                let msg = match bad {
                                    Some(h) => {
                                        let inner = variants.iter().find(|(n, _)| *n == h).and_then(|(_, tys)| tys.iter().find_map(|t| self.not_send_reason(t))).unwrap_or(why.clone());
                                        format!("the message `{}(..)` of actor `{}` must be `Send` (messages are handed to another thread): {}", h, actor, inner)
                                    }
                                    None => format!("a message of actor `{}` must be `Send` (messages are handed to another thread): {}", actor, why),
                                };
                                self.errors.push(TypeError { message: msg, context: ctx.into() });
                            }
                            return Ty::Generic("ActorRef".into(), vec![GenericArg::Type(Ty::Named(actor))]);
                        }
                        n if env.get(n).is_none() && !self.functions.contains_key(n) && self.ambiguous_message(n).is_some() => {
                            let actors = self.ambiguous_message(n).unwrap_or_default();
                            for a in args {
                                self.check_expr(&a.value, None, env, ctx);
                            }
                            let spelled: Vec<String> = actors.iter().map(|a| format!("`{}::{}(..)`", a, n)).collect();
                            self.errors.push(TypeError {
                                message: format!("the message name `{}` is defined by several actors ({}): the bare name is ambiguous; write {} (Document 12 §11.5)", n, actors.join(", "), spelled.join(" or ")),
                                context: ctx.into(),
                            });
                            return Ty::Never;
                        }
                        "join" if !self.functions.contains_key("join") => {
                            for a in args {
                                self.check_expr(&a.value, None, env, ctx);
                            }
                            self.errors.push(TypeError {
                                message: "`join(..)` must be awaited directly and takes 2 to 8 futures (`let (a, b) = await join(fa(), fb());`) or one array literal of futures (`await join([f(), g()])`) (Document 12 §3.3, §11.4)".into(),
                                context: ctx.into(),
                            });
                            return Ty::Unit;
                        }
                        "pinToCore" if !self.functions.contains_key(name.as_str()) => {
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`pinToCore` takes exactly one argument (the core number, `usize`), found {}", args.len()), context: ctx.into() });
                            }
                            for a in args {
                                let at = self.check_expr(&a.value, Some(&Ty::Usize), env, ctx);
                                if at != Ty::Usize && !ty_has_infer(&at) && at != Ty::Never {
                                    self.errors.push(TypeError { message: format!("`pinToCore` needs a `usize` core number, found `{}`", at), context: ctx.into() });
                                }
                            }
                            return Ty::Unit;
                        }
                        "Ok" | "Err" | "Some" => {
                            return self.check_variant_ctor(name, args, expected, env, ctx);
                        }
                        "panic" | "assert" | "ensure" if !self.functions.contains_key(name.as_str()) => {
                            return self.check_error_intrinsic(name, args, expected, env, ctx);
                        }
                        "alloc" | "dealloc" if !self.functions.contains_key(name.as_str()) => {
                            return self.check_alloc_intrinsic(name, args, env, ctx);
                        }
                        "copyNonOverlapping" | "copy" | "dropInPlace" if !self.functions.contains_key(name.as_str()) => {
                            return self.check_ptr_intrinsic(name, args, env, ctx);
                        }
                        _ => {}
                    }
                }
                // Phase 12 M1: calling a value of function type -- a local variable (it shadows
                // a function of the same name), a parenthesised/field/index/call result.
                let value_callee = match callee.as_ref() {
                    Expr::Ident(n) => env.get(n).is_some(),
                    Expr::Paren(_) | Expr::Field { .. } | Expr::Index { .. } | Expr::Call { .. } => true,
                    _ => false,
                };
                if value_callee {
                    let ct = self.check_expr(callee, None, env, ctx);
                    let ct = self.zonk(&ct);
                    let fnty = match &ct {
                        Ty::Fn(..) => Some(ct.clone()),
                        Ty::Ref(_, i) if matches!(**i, Ty::Fn(..)) => Some((**i).clone()),
                        _ => None,
                    };
                    match fnty {
                        Some(Ty::Fn(ps, r)) => {
                            if ps.len() != args.len() {
                                self.errors.push(TypeError {
                                    message: format!("a value of type `{}` takes {} argument(s), but {} were given", ct, ps.len(), args.len()),
                                    context: ctx.into(),
                                });
                            }
                            for (i, a) in args.iter().enumerate() {
                                self.check_expr(&a.value, ps.get(i), env, ctx);
                            }
                            return *r;
                        }
                        _ => {
                            for a in args {
                                self.check_expr(&a.value, None, env, ctx);
                            }
                            if ct != Ty::Unit || !self.saw_unresolved {
                                self.errors.push(TypeError {
                                    message: format!("cannot call a value of type `{}`: only function values (`fn(..) -> ..`, closures) can be called", ct),
                                    context: ctx.into(),
                                });
                            }
                            return Ty::Unit;
                        }
                    }
                }
                // `channel::<T>()`, `channel::<T>(n)`, `channelUnbounded::<T>()` (Document 12 §11.13)
                if let Expr::TurbofishPath { path, gens } = callee.as_ref() {
                    if path.len() == 1 && (path[0] == "channel" || path[0] == "channelUnbounded") && !self.functions.contains_key(path[0].as_str()) {
                        let unbounded = path[0] == "channelUnbounded";
                        let max_args = if unbounded { 0 } else { 1 };
                        if gens.len() != 1 || gens[0].1.len() != 1 {
                            self.errors.push(TypeError {
                                message: format!("`{0}` takes exactly one type argument: `{0}::<T>()` (Document 12 §11.13)", path[0]),
                                context: ctx.into(),
                            });
                            return Ty::Unit;
                        }
                        if args.len() > max_args {
                            self.errors.push(TypeError {
                                message: if unbounded {
                                    "`channelUnbounded::<T>()` takes no arguments (Document 12 §11.13)".to_string()
                                } else {
                                    format!("`channel::<T>(n)` takes at most one argument, the capacity; found {} (Document 12 §11.13)", args.len())
                                },
                                context: ctx.into(),
                            });
                        }
                        for a in args {
                            let at = self.check_expr(&a.value, Some(&Ty::Usize), env, ctx);
                            let at = self.zonk(&at);
                            if !ty_has_infer(&at) && !matches!(at, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Usize) {
                                self.errors.push(TypeError {
                                    message: format!("the capacity of `channel::<T>(n)` must be an integer, found `{}` (Document 12 §11.13)", at),
                                    context: ctx.into(),
                                });
                            }
                        }
                        let elem = resolve_type(&gens[0].1[0]);
                        return Ty::Tuple(vec![crate::channels::sender_of(&elem), crate::channels::receiver_of(&elem)]);
                    }
                }
                if let Expr::Ident(n) = callee.as_ref() {
                    if (n == "channel" || n == "channelUnbounded") && !self.functions.contains_key(n.as_str()) && env.get(n).is_none() {
                        self.errors.push(TypeError {
                            message: format!("`{0}` needs its message type: write `{0}::<T>()` (Document 12 §11.13)", n),
                            context: ctx.into(),
                        });
                        return Ty::Unit;
                    }
                }
                // `sizeOf::<T>()` / `alignOf::<T>()` (Document 23 §17.13): compiler-known, safe
                if let Expr::TurbofishPath { path, gens } = callee.as_ref() {
                    if path.len() == 1 && (path[0] == "sizeOf" || path[0] == "alignOf") && !self.functions.contains_key(path[0].as_str()) {
                        if gens.len() != 1 || gens[0].1.len() != 1 || !args.is_empty() {
                            self.errors.push(TypeError {
                                message: format!("`{0}` is written `{0}::<T>()`: exactly one type argument and no arguments (Document 23 §17.13)", path[0]),
                                context: ctx.into(),
                            });
                        }
                        return Ty::Usize;
                    }
                }
                if let Expr::Ident(n) = callee.as_ref() {
                    if (n == "sizeOf" || n == "alignOf") && !self.functions.contains_key(n.as_str()) && env.get(n).is_none() {
                        self.errors.push(TypeError {
                            message: format!("`{0}` needs its type argument: write `{0}::<T>()` (Document 23 §17.13)", n),
                            context: ctx.into(),
                        });
                        return Ty::Usize;
                    }
                }
                let (callee_name, explicit_targs): (Option<&String>, Vec<Type>) = match callee.as_ref() {
                    Expr::Ident(n) => (Some(n), Vec::new()),
                    Expr::TurbofishPath { path, gens } if path.len() == 1 && gens.len() == 1 => (Some(&path[0]), gens[0].1.clone()),
                    _ => (None, Vec::new()),
                };
                if let Some(name) = callee_name {
                    if let Some(shape) = self.functions.get(name).cloned() {
                        if shape.generics.is_empty() {
                            for (i, arg) in args.iter().enumerate() {
                                let exp = shape.params.get(i);
                                self.check_expr(&arg.value, exp, env, ctx);
                            }
                            return shape.ret;
                        }
                        // Generic function call (Document 8 §2): infer
                        // each type parameter from the actual argument
                        // types via structural unification against the
                        // (TypeParam-marked) declared parameter types,
                        // then verify every `where`-clause bound
                        // (§3's `T: A + B`) against the *concrete*
                        // inferred type using Phase 4's impl registry.
                        // Substituting a concrete `Ty` here (never a
                        // `Ty::DynTrait`) is what makes this resolve
                        // through static/monomorphized dispatch, not
                        // the `dyn` vtable machinery Phase 4 built for
                        // the unrelated `dyn Trait` case — this phase's
                        // "zero dyn dispatch for generic-only code"
                        // exit criterion holds by construction, not by
                        // a separate runtime check (there is no runtime
                        // yet); see PROGRESS.md's verification section
                        // for the concrete test that confirms it.
                        let arg_tys: Vec<Ty> = args.iter()
                            .map(|a| self.check_expr(&a.value, None, env, ctx))
                            .collect();
                        let mut subst: HashMap<String, Ty> = HashMap::new();
                        // Explicit `f::<T, ..>(..)` (Doc 23 §17.2) seeds the
                        // substitution, in declaration order of the type params.
                        let tparam_names: Vec<String> = shape.generics.iter()
                            .map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() })
                            .collect();
                        let const_names: Vec<String> = shape.generics.iter()
                            .filter_map(|g| if let GenericParam::Const { name, .. } = g { Some(name.clone()) } else { None })
                            .collect();
                        for (pn, ta) in tparam_names.iter().zip(explicit_targs.iter()) {
                            subst.insert(pn.clone(), resolve_targ(ta));
                        }
                        for (p, a) in shape.params.iter().zip(arg_tys.iter()) {
                            unify_infer(p, a, &mut subst);
                        }
                        // One const parameter fixed to two different values by two arguments
                        // (`K` in `Matrix<f64,R,K>` and `Matrix<f64,K,C>`) is a dimension mismatch.
                        for (p, a) in shape.params.iter().zip(arg_tys.iter()) {
                            if let Some(msg) = const_conflict(p, a, &subst) {
                                self.errors.push(TypeError {
                                    message: format!("{} in call to `{}` (Document 8 §8/§9: dimension mismatch is a compile-time error)", msg, name),
                                    context: ctx.into(),
                                });
                            }
                        }
                        // Parameters only the result type mentions (`identity::<N>() -> [i32; N]`)
                        // may be fixed by the expected type.
                        if let Some(exp) = expected {
                            let mut from_ret: HashMap<String, Ty> = HashMap::new();
                            unify_infer(&shape.ret, exp, &mut from_ret);
                            for (k, v) in from_ret {
                                if tparam_names.contains(&k) && !subst.contains_key(&k) && !ty_has_infer(&v) {
                                    subst.insert(k, v);
                                }
                            }
                        }
                        for n in &const_names {
                            if !subst.contains_key(n) {
                                self.errors.push(TypeError {
                                    message: format!("cannot infer const generic parameter `{}` of `{}`; pass it explicitly, e.g. `{}::<3>(..)`, or annotate the result (Document 5 rule 6)", n, name, name),
                                    context: ctx.into(),
                                });
                                subst.insert(n.clone(), Ty::ConstVal(0));
                            }
                        }
                        // A parameter no argument fixed becomes an inference variable: a later
                        // use may still determine it (Doc 5 rule 4/6); if not, it is reported.
                        for n in &tparam_names {
                            if !subst.contains_key(n) {
                                let v = self.fresh_var(format!("cannot infer type parameter `{}` of generic function `{}`; add an explicit annotation or turbofish, e.g. `{}::<..>(..)` (Document 5 rule 6)", n, name, name), ctx);
                                subst.insert(n.clone(), v);
                            }
                        }
                        for (param_name, trait_names) in &shape.bounds {
                            // `Into<U>` is the built-in blanket trait: it is checked below, through `From`.
                            let trait_names: Vec<String> = trait_names.iter().filter(|n| !(n.as_str() == "Into" && !self.traits.contains_key("Into"))).cloned().collect();
                            let trait_names = &trait_names;
                            if let Some(concrete) = subst.get(param_name).map(|c| self.zonk(c)) {
                                let concrete = &concrete;
                                if ty_has_infer(concrete) {
                                    // type not fixed yet: check the bound once it is (finalize_inference)
                                    for tn in trait_names {
                                        self.pending_bounds.push((concrete.clone(), tn.clone(), param_name.clone(), name.clone(), ctx.to_string()));
                                    }
                                    continue;
                                }
                                for tn in trait_names {
                                    // Inside a generic body a `T`-typed argument satisfies a
                                    // bound only if the enclosing function declares it.
                                    let ok = match concrete {
                                        Ty::Named(n) if self.cur_tparams.contains(n) => self.cur_bounds.iter().any(|(p, bs)| p == n && bs.contains(tn)),
                                        _ => self.satisfies_bound(concrete, tn),
                                    };
                                    if !ok {
                                        self.errors.push(TypeError {
                                            message: format!(
                                                "type `{}` does not satisfy bound `{}` required for generic parameter `{}` of `{}` (Document 8 §2/§3)",
                                                concrete, tn, param_name, name
                                            ),
                                            context: ctx.into(),
                                        });
                                    }
                                }
                            }
                        }
                        // Parameterised bounds (`T: Into<Meters>`, `T: Convert<f64>`): the argument
                        // list must match too (Phase 11b M5).
                        for (p, tn, bargs) in &shape.bound_args {
                            let Some(concrete) = subst.get(p).map(|c| self.zonk(c)) else { continue };
                            let sargs: Vec<Ty> = bargs.iter().map(|a| self.zonk(&substitute_type_params(a, &subst))).collect();
                            if ty_has_infer(&concrete) || self.mentions_tparam(&concrete) || sargs.iter().any(|a| ty_has_infer(a) || self.mentions_tparam(a)) {
                                continue;
                            }
                            let ok = if tn == "Into" && !self.traits.contains_key("Into") {
                                sargs.first().map(|u| *u == concrete || self.from_impl_exists(&concrete, u)).unwrap_or(false)
                            } else {
                                ty_lookup_name(&concrete)
                                    .and_then(|k| self.impls_by_type.get(&k))
                                    .map(|v| v.iter().any(|r| r.trait_name.as_deref() == Some(tn.as_str()) && r.trait_args == sargs))
                                    .unwrap_or(false)
                            };
                            if !ok {
                                self.errors.push(TypeError {
                                    message: format!(
                                        "type `{}` does not satisfy bound `{}` required for generic parameter `{}` of `{}` (Document 8 §2/§3)",
                                        concrete, trait_label(tn, &sargs), p, name
                                    ),
                                    context: ctx.into(),
                                });
                            }
                        }
                        // A parameter no argument fixed becomes an inference variable: a later
                        // use may still determine it (Doc 5 rule 4/6); if not, it is reported.
                        let tys: Vec<Option<Ty>> = tparam_names.iter().map(|n| subst.get(n).cloned()).collect();
                        if tys.iter().all(|t| t.as_ref().map(|t| !self.mentions_tparam(t)).unwrap_or(false)) {
                            self.instances.insert(callee.as_ref() as *const Expr as usize, (name.clone(), tys.into_iter().flatten().collect()));
                        }
                        return substitute_type_params(&shape.ret, &subst);
                    }
                }
                if let Expr::Path(path) = callee.as_ref() {
                    if let [tn, fname] = path.as_slice() {
                        if tn == "Box" && fname == "new" && !self.structs.contains_key("Box") {
                            let inner_exp = match expected {
                                Some(Ty::Generic(n, a)) if n == "Box" && !a.is_empty() => match &a[0] { GenericArg::Type(t) => Some(t.clone()), _ => None },
                                _ => None,
                            };
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`Box::new` takes exactly one argument, found {}", args.len()), context: ctx.into() });
                            }
                            let inner_exp = inner_exp.filter(|t| !matches!(t, Ty::DynTrait(..)));
                            let mut it = match args.first() { Some(a) => self.check_expr(&a.value, inner_exp.as_ref(), env, ctx), None => Ty::Unit };
                            if let Some(e) = inner_exp { if matches!(it, Ty::Ref(..)) && !matches!(e, Ty::Ref(..)) { it = e; } }
                            return Ty::Generic("Box".into(), vec![GenericArg::Type(it)]);
                        }
                        // `Box::newIn(value, borrow allocator)` (Doc 13 §3.2): the box lives in the given allocator
                        if tn == "Box" && fname == "newIn" && !self.structs.contains_key("Box") {
                            let inner_exp = match expected {
                                Some(Ty::Generic(n, a)) if n == "Box" && !a.is_empty() => match &a[0] { GenericArg::Type(t) => Some(t.clone()), _ => None },
                                _ => None,
                            };
                            if args.len() != 2 {
                                self.errors.push(TypeError { message: format!("`Box::newIn` takes two arguments (the value and `borrow <allocator>`), found {}", args.len()), context: ctx.into() });
                            }
                            let inner_exp = inner_exp.filter(|t| !matches!(t, Ty::DynTrait(..)));
                            let mut it = match args.first() { Some(a) => self.check_expr(&a.value, inner_exp.as_ref(), env, ctx), None => Ty::Unit };
                            if let Some(e) = inner_exp { if matches!(it, Ty::Ref(..)) && !matches!(e, Ty::Ref(..)) { it = e; } }
                            let mut alloc_ty = Ty::Unit;
                            if let Some(a) = args.get(1) {
                                let at = self.check_expr(&a.value, None, env, ctx);
                                match &at {
                                    Ty::Ref(_, i) if self.satisfies_bound(i, "Allocator") => alloc_ty = (**i).clone(),
                                    Ty::Ref(_, i) => self.errors.push(TypeError { message: format!("`{}` does not implement `Allocator` (needed by `Box::newIn`, Document 13 §3.2)", i), context: ctx.into() }),
                                    other => self.errors.push(TypeError { message: format!("`Box::newIn` needs `borrow <allocator>` as its second argument, found `{}` (Document 13 §3.2)", other), context: ctx.into() }),
                                }
                            }
                            return Ty::Generic("Box".into(), vec![GenericArg::Type(it), GenericArg::Type(alloc_ty)]);
                        }
                        if crate::locks::is_lock_generic(tn) && fname == "new" && !self.structs.contains_key(tn.as_str()) {
                            let inner_exp = match expected {
                                Some(Ty::Generic(n, a)) if n == tn && !a.is_empty() => match &a[0] { GenericArg::Type(t) => Some(t.clone()), _ => None },
                                _ => None,
                            };
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`{}::new` takes exactly one argument, the protected value (Document 14 §9.5)", tn), context: ctx.into() });
                            }
                            let it = match args.first() { Some(a) => self.check_expr(&a.value, inner_exp.as_ref(), env, ctx), None => Ty::Unit };
                            return Ty::Generic(tn.clone(), vec![GenericArg::Type(it)]);
                        }
                        if tn == "Spinlock" && fname == "new" && !self.structs.contains_key("Spinlock") {
                            if !args.is_empty() {
                                self.errors.push(TypeError { message: "`Spinlock::new` takes no argument: a spinlock protects code, not a value (Document 14 §6)".into(), context: ctx.into() });
                                for a in args {
                                    self.check_expr(&a.value, None, env, ctx);
                                }
                            }
                            return Ty::Named("Spinlock".into());
                        }
                        if tn == "Atomic" && fname == "new" && !self.structs.contains_key("Atomic") {
                            let inner_exp = match expected {
                                Some(Ty::Generic(n, a)) if n == "Atomic" && !a.is_empty() => match &a[0] { GenericArg::Type(t) => Some(t.clone()), _ => None },
                                _ => None,
                            };
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: "`Atomic::new` takes exactly one argument, the initial value (Document 14 §9.4)".into(), context: ctx.into() });
                            }
                            let it = match args.first() { Some(a) => self.check_expr(&a.value, inner_exp.as_ref(), env, ctx), None => Ty::Unit };
                            let it = if matches!(it, Ty::Infer(_)) { inner_exp.clone().unwrap_or(it) } else { it };
                            self.check_atomic_elem(&it, ctx);
                            return Ty::Generic("Atomic".into(), vec![GenericArg::Type(it)]);
                        }
                        if matches!(tn.as_str(), "Rc" | "Arc") && fname == "new" && !self.structs.contains_key(tn.as_str()) {
                            let inner_exp = match expected {
                                Some(Ty::Generic(n, a)) if n == tn && !a.is_empty() => match &a[0] { GenericArg::Type(t) => Some(t.clone()), _ => None },
                                _ => None,
                            };
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`{}::new` takes exactly one argument, found {}", tn, args.len()), context: ctx.into() });
                            }
                            // `Rc::new(x)` where `Rc<dyn T>` is expected: `x` is a concrete value, unsized afterwards
                            let inner_exp = inner_exp.filter(|t| !matches!(t, Ty::DynTrait(..)));
                            let it = match args.first() { Some(a) => self.check_expr(&a.value, inner_exp.as_ref(), env, ctx), None => Ty::Unit };
                            return Ty::Generic(tn.clone(), vec![GenericArg::Type(it)]);
                        }
                        if matches!(tn.as_str(), "Rc" | "Arc") && matches!(fname.as_str(), "strongCount" | "weakCount") && !self.structs.contains_key(tn.as_str()) {
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`{}::{}` takes exactly one argument (`borrow` the pointer), found {}", tn, fname, args.len()), context: ctx.into() });
                            }
                            for a in args {
                                let at = self.check_expr(&a.value, None, env, ctx);
                                let ok = matches!(&at, Ty::Ref(_, i) if matches!(&**i, Ty::Generic(n, _) if n == tn));
                                if !ok {
                                    self.errors.push(TypeError { message: format!("`{}::{}` needs `borrow <{}<T>>`, found `{}`", tn, fname, tn, at), context: ctx.into() });
                                }
                            }
                            return Ty::Usize;
                        }
                        if tn == "String" && fname == "from" && !self.structs.contains_key("String") {
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`String::from` takes exactly one argument, found {}", args.len()), context: ctx.into() });
                            }
                            if let Some(a) = args.first() {
                                let at = self.check_expr(&a.value, Some(&Ty::StringTy), env, ctx);
                                let ok = at == Ty::StringTy || matches!(&at, Ty::Ref(_, i) if **i == Ty::Str);
                                if !ok {
                                    self.errors.push(TypeError { message: format!("`String::from` needs a string (`&str` or `String`), found `{}`", at), context: ctx.into() });
                                }
                            }
                            return Ty::StringTy;
                        }
                    }
                }
                if let Expr::Ident(name) = callee.as_ref() {
                    if name == "drop" && !self.functions.contains_key("drop") {
                        if args.len() != 1 {
                            self.errors.push(TypeError { message: format!("`drop` takes exactly one argument, found {}", args.len()), context: ctx.into() });
                        }
                        for a in args { self.check_expr(&a.value, None, env, ctx); }
                        return Ty::Unit;
                    }
                }
                {
                    let gp: Option<(&Vec<String>, &[(usize, Vec<Type>)])> = match callee.as_ref() {
                        Expr::Path(p) => Some((p, &[][..])),
                        Expr::TurbofishPath { path, gens } => Some((path, &gens[..])),
                        _ => None,
                    };
                    if let Some((path, gens)) = gp {
                        if let [tn, fname] = path.as_slice() {
                            let is_variant = self.enums.get(tn).map(|e| e.variants.iter().any(|(n, _)| n == fname)).unwrap_or(false);
                            if self.generic_impls.contains_key(tn) && !is_variant {
                                let (tn, fname) = (tn.clone(), fname.clone());
                                return self.check_generic_assoc_call(callee, &tn, &fname, gens, args, expected, env, ctx);
                            }
                        }
                    }
                }
                if let Expr::Path(path) = callee.as_ref() {
                    // Phase 11a: associated function `Type::name(args)` /
                    // `Self::name(args)` (Document 7 §2.3's `User::newUser`).
                    if let [tn, fname] = path.as_slice() {
                        let type_name = if tn == "Self" { self.self_type.as_ref().map(|t| t.to_string()) } else { Some(tn.clone()) };
                        let is_variant = self.enums.get(tn).map(|e| e.variants.iter().any(|(n, _)| n == fname)).unwrap_or(false);
                        if let (Some(type_name), false) = (type_name, is_variant) {
                            // Several impls of one generic trait (`From<A>`, `From<B>` for the same
                            // type, Document 11 §2): the general generic-trait mechanism picks one.
                            let cands = self.trait_candidates(&type_name, fname);
                            if !cands.is_empty() && !self.has_inherent(&type_name, fname) {
                                return self.choose_trait_impl(expr as *const Expr as usize, &type_name, fname, cands, args, expected, env, ctx);
                            }
                            let sig = self.resolve_method(&Ty::Named(type_name), fname);
                            if let Some(sig) = sig {
                                for (i, arg) in args.iter().enumerate() {
                                    self.check_expr(&arg.value, sig.params.get(i), env, ctx);
                                }
                                return sig.ret;
                            }
                        }
                    }
                    if let [enum_name, variant_name] = path.as_slice() {
                        if let Some(shape) = self.enums.get(enum_name).cloned() {
                            if !shape.generics.is_empty() {
                                let (en, vn) = (enum_name.clone(), variant_name.clone());
                                return self.check_generic_variant(callee, &en, &vn, &shape, args, expected, env, ctx);
                            }
                            match shape.variants.iter().find(|(n, _)| n == variant_name) {
                                Some((_, data_tys)) => {
                                    for (i, arg) in args.iter().enumerate() {
                                        let exp = data_tys.get(i);
                                        self.check_expr(&arg.value, exp, env, ctx);
                                    }
                                    if args.len() != data_tys.len() {
                                        self.errors.push(TypeError {
                                            message: format!(
                                                "`{}::{}` expects {} argument(s), found {}",
                                                enum_name, variant_name, data_tys.len(), args.len()
                                            ),
                                            context: ctx.into(),
                                        });
                                    }
                                    return Ty::Named(enum_name.clone());
                                }
                                None => {
                                    self.errors.push(TypeError {
                                        message: self.no_variant_message(enum_name, variant_name),
                                        context: ctx.into(),
                                    });
                                    return Ty::Named(enum_name.clone());
                                }
                            }
                        }
                    }
                }
                for arg in args {
                    self.check_expr(&arg.value, None, env, ctx);
                }
                // `P(a: 1, b: 2)` on a tuple struct (the constructor call was not lowered because it
                // names its arguments): report it here so `check` and `build` agree.
                if let Expr::Ident(n) = callee.as_ref() {
                    if self.structs.get(n).map(|s| s.is_tuple).unwrap_or(false) && !self.functions.contains_key(n.as_str()) && args.iter().any(|a| a.name.is_some()) {
                        self.errors.push(TypeError {
                            message: format!("named arguments are only allowed when calling a function, not the tuple-struct constructor `{}` (Document 7 §2.4, Document 10 §2)", n),
                            context: ctx.into(),
                        });
                        return Ty::Named(n.clone());
                    }
                }
                self.saw_unresolved = true;
                expected.cloned().unwrap_or(Ty::Unit)
            }

            Expr::MethodCall { receiver, name, args, gens } => {
                let raw_recv = strip_refs(self.check_expr(receiver, None, env, ctx));
                if let Ty::RawPtr(m, pointee) = &raw_recv {
                    // Document 23 §17.13: `add`, `sub`, `offset`, `offsetFrom`, `isNull`, `read`, `write`
                    return self.check_ptr_method(&raw_recv, *m, (**pointee).clone(), name, args, env, ctx);
                }
                if let Ty::ResultTy(..) = &raw_recv {
                    // Document 14 §2 uses `r.isOk()` on the result of `compareAndSwap`
                    if matches!(name.as_str(), "isOk" | "isErr") {
                        if !args.is_empty() {
                            self.errors.push(TypeError { message: format!("`{}` takes no arguments", name), context: ctx.into() });
                        }
                        return Ty::Bool;
                    }
                }
                {
                    let peeled = peel_box(raw_recv.clone());
                    if let Ty::Generic(an, aa) = &peeled {
                        let direct = matches!(&raw_recv, Ty::Generic(n, _) if n == "Atomic");
                        let atomic_name = matches!(name.as_str(), "load" | "store" | "swap" | "fetchAdd" | "fetchSub" | "fetchAnd" | "fetchOr" | "fetchXor" | "compareAndSwap");
                        // `arc.clone()` on an `Arc<Atomic<T>>` is the Arc's own method
                        if an == "Atomic" && !self.structs.contains_key("Atomic") && (direct || atomic_name) {
                            if let Some(GenericArg::Type(et)) = aa.first() {
                                let et = et.clone();
                                return self.check_atomic_method(&et, name, args, env, ctx);
                            }
                        }
                    }
                }
                {
                    let peeled = peel_box(raw_recv.clone());
                    let lock_methods = ["lock", "tryLock", "read", "write", "tryRead", "tryWrite", "acquire"];
                    let direct = matches!(&raw_recv, Ty::Generic(n, _) if crate::locks::is_lock_generic(n)) || matches!(&raw_recv, Ty::Named(n) if n == "Spinlock");
                    let is_lock = match &peeled {
                        Ty::Generic(n, _) => crate::locks::is_lock_generic(n) && !self.structs.contains_key(n.as_str()),
                        Ty::Named(n) => n == "Spinlock" && !self.structs.contains_key("Spinlock"),
                        _ => false,
                    };
                    // `arc.clone()` on an `Arc<Mutex<T>>` is the Arc's own method
                    if is_lock && (direct || lock_methods.contains(&name.as_str())) {
                        return self.check_lock_method(expr as *const Expr as usize, &peeled, name, args, env, ctx);
                    }
                }
                if let Ty::Generic(gn, ga) = &raw_recv {
                    let inner = match ga.first() { Some(GenericArg::Type(t)) => Some(t.clone()), _ => None };
                    let is_arc_weak = gn == "Weak" && matches!(ga.get(1), Some(GenericArg::Type(Ty::Named(k))) if k == "Arc");
                    match (gn.as_str(), name.as_str(), inner) {
                        ("JoinHandle", "join", Some(t)) if args.is_empty() => {
                            self.join_receivers.insert(receiver.as_ref() as *const Expr as usize);
                            return t;
                        }
                        ("ActorRef", "send", Some(t)) => {
                            if args.len() != 1 {
                                self.errors.push(TypeError { message: format!("`send` takes exactly one message, found {} arguments", args.len()), context: ctx.into() });
                                return Ty::Unit;
                            }
                            let at = self.check_expr(&args[0].value, Some(&t), env, ctx);
                            let at = self.zonk(&at);
                            if at != t && at != Ty::Never && !ty_has_infer(&at) {
                                self.errors.push(TypeError {
                                    message: format!("`send` on `ActorRef<{0}>` needs a message of actor `{0}` (build one with `{0}::handlerName(..)` or the bare handler name), found `{1}`", t, at),
                                    context: ctx.into(),
                                });
                            }
                            return Ty::Unit;
                        }
                        ("ActorRef", other, Some(_)) => {
                            self.errors.push(TypeError { message: format!("`ActorRef` has only `send(message)` (found `{}`); an actor's state is private (Document 12 §8, §11.5)", other), context: ctx.into() });
                            return Ty::Unit;
                        }
                        ("JoinHandle", other, Some(_)) => {
                            self.errors.push(TypeError { message: format!("`JoinHandle` has only `join()` (found `{}`)", other), context: ctx.into() });
                            return Ty::Unit;
                        }
                        ("Generator", "next", Some(t)) if args.is_empty() => {
                            // `next` advances the generator: like a `borrow mut self` method it needs a `mut` binding
                            let mut root: &Expr = receiver;
                            loop {
                                match root {
                                    Expr::Paren(i) => root = i,
                                    Expr::Field { expr, .. } | Expr::Index { expr, .. } => root = expr,
                                    _ => break,
                                }
                            }
                            if let Expr::Ident(n) = root {
                                if env.is_immut(n) && !matches!(env.get(n), Some(Ty::Ref(..))) {
                                    self.errors.push(TypeError {
                                        message: format!("cannot call `next` on `{}`: it advances the generator, so `{}` must be declared `mut` (`let mut {}`)", n, n, n),
                                        context: ctx.into(),
                                    });
                                }
                            }
                            return Ty::OptionTy(Box::new(t));
                        }
                        ("Sender" | "Receiver", _, Some(t)) if !self.structs.contains_key(gn.as_str()) => {
                            return self.check_chan_method(expr as *const Expr as usize, gn == "Sender", &raw_recv, &t, name, args, env, ctx);
                        }
                        ("Rc" | "Arc", "clone", Some(_)) if args.is_empty() => return raw_recv.clone(),
                        ("Rc", "downgrade", Some(t)) if args.is_empty() => return Ty::Generic("Weak".into(), vec![GenericArg::Type(t)]),
                        ("Arc", "downgrade", Some(t)) if args.is_empty() => return Ty::Generic("Weak".into(), vec![GenericArg::Type(t), GenericArg::Type(Ty::Named("Arc".into()))]),
                        ("Weak", "clone", Some(_)) if args.is_empty() => return raw_recv.clone(),
                        ("Weak", "upgrade", Some(t)) if args.is_empty() => {
                            let strong = Ty::Generic(if is_arc_weak { "Arc" } else { "Rc" }.into(), vec![GenericArg::Type(t)]);
                            return Ty::OptionTy(Box::new(strong));
                        }
                        ("Rc" | "Arc" | "Weak", "clone" | "downgrade" | "upgrade", _) => {
                            self.errors.push(TypeError { message: format!("`{}::{}` takes no arguments (and `{}` has no such method)", gn, name, raw_recv), context: ctx.into() });
                            return Ty::Unit;
                        }
                        _ => {}
                    }
                }
                let recv_ty = peel_box(raw_recv);
                if name == "drop" && args.is_empty() {
                    if let Some(key) = ty_lookup_name(&recv_ty) {
                        if self.has_drop_impl_named(&key) {
                            self.errors.push(TypeError {
                                message: format!("explicit destructor calls are not allowed (`x.drop()` on `{}`); use `drop(x)` (Document 6 §9.9, rule 4)", recv_ty),
                                context: ctx.into(),
                            });
                            return Ty::Unit;
                        }
                    }
                }
                let call_addr = expr as *const Expr as usize;
                // Phase 11b M5: impls of a generic trait (`impl Convert<f64> for i32`) are
                // told apart by the call's arguments and expected type.
                if let Some(key) = ty_lookup_name(&recv_ty) {
                    let cands = self.trait_candidates(&key, name);
                    let own_generic = self.impls_by_type.get(&key).map(|v| v.iter().any(|r| r.methods.get(name).map(|m| !m.own.is_empty()).unwrap_or(false))).unwrap_or(false);
                    if !cands.is_empty() && !self.has_inherent(&key, name) && !own_generic {
                        return self.choose_trait_impl(call_addr, &recv_ty.to_string(), name, cands, args, expected, env, ctx);
                    }
                }
                if name == "into" && args.is_empty() {
                    if let Some(t) = self.check_into(call_addr, &recv_ty, expected, ctx) {
                        return t;
                    }
                }
                if let Some(key) = ty_lookup_name(&recv_ty) {
                    if self.mut_self_methods.contains(&(key, name.clone())) {
                        let recv_rg = match self.expr_types.get(&(receiver.as_ref() as *const Expr as usize)) {
                            Some(t) => crate::locks::is_read_guard(t) || matches!(t, Ty::Ref(_, i) if crate::locks::is_read_guard(i)),
                            None => false,
                        };
                        if recv_rg || self.expr_through_read_guard(receiver) {
                            self.errors.push(TypeError {
                                message: format!("cannot call the `borrow mut self` method `{}` through a read guard: `RwLock::read` gives shared access only; take `write()` (Document 14 §9.5)", name),
                                context: ctx.into(),
                            });
                        } else if self.expr_through_shared(receiver) || matches!(self.expr_types.get(&(receiver.as_ref() as *const Expr as usize)), Some(Ty::Generic(n, _)) if n == "Rc" || n == "Arc") || matches!(self.expr_types.get(&(receiver.as_ref() as *const Expr as usize)), Some(Ty::Ref(_, i)) if matches!(&**i, Ty::Generic(n, _) if n == "Rc" || n == "Arc")) {
                            self.errors.push(TypeError {
                                message: format!("cannot call the `borrow mut self` method `{}` through an `Rc`/`Arc`: it gives shared, immutable access (interior mutation needs `Atomic`/`Mutex`, Document 12/14; Document 6 §6)", name),
                                context: ctx.into(),
                            });
                        }
                    }
                }
                let sig = self.resolve_method(&recv_ty, name);
                match sig {
                    Some(sig) if !sig.own.is_empty() => self.check_generic_method_call(call_addr, &recv_ty, name, sig, args, gens, env, ctx),
                    Some(sig) => {
                        for (i, arg) in args.iter().enumerate() {
                            self.check_expr(&arg.value, sig.params.get(i), env, ctx);
                        }
                        if args.len() != sig.params.len() {
                            self.errors.push(TypeError {
                                message: format!(
                                    "method `{}` on `{}` expects {} argument(s), found {}",
                                    name, recv_ty, sig.params.len(), args.len()
                                ),
                                context: ctx.into(),
                            });
                        }
                        sig.ret
                    }
                    None => {
                        for arg in args {
                            self.check_expr(&arg.value, None, env, ctx);
                        }
                        // Only report "no such method" when the receiver
                        // is a type this checker actually has full
                        // knowledge of (a locally-declared struct/enum,
                        // or a dyn-Trait whose trait is locally
                        // declared) -- for anything else (foreign types,
                        // primitives, stdlib collections with no
                        // registered methods yet) Phase 4 doesn't have
                        // enough information to say the method doesn't
                        // exist, so it stays silent rather than
                        // fabricating a false error, consistent with
                        // Phase 3's existing field-access behavior for
                        // unknown base types.
                        let known_base = match &recv_ty {
                            Ty::Named(n) => self.structs.contains_key(n) || self.enums.contains_key(n) || self.cur_tparams.contains(n),
                            Ty::Generic(n, _) => self.structs.contains_key(n) || self.enums.contains_key(n),
                            Ty::DynTrait(n, ..) => self.traits.contains_key(n),
                            Ty::RawPtr(..) => {
                                self.errors.push(TypeError {
                                    message: format!("method `{}` on a raw pointer: pointer methods are not yet supported -- decided with the library that needs them (Document 23 §17.9 specifies none)", name),
                                    context: ctx.into(),
                                });
                                false
                            }
                            _ => false,
                        };
                        if known_base {
                            self.errors.push(TypeError {
                                message: format!("no method named `{}` found for type `{}`{}", name, recv_ty, if matches!(&recv_ty, Ty::Named(n) if self.cur_tparams.contains(n)) { " -- add a trait bound that provides it, e.g. `where T: Trait` (Document 8 §2)" } else { "" }),
                                context: ctx.into(),
                            });
                        }
                        self.saw_unresolved = true;
                        expected.cloned().unwrap_or(Ty::Unit)
                    }
                }
            }

            Expr::Borrow { expr: inner, mutable } => {
                let inner_expected = match expected {
                    // a slice target `&[T]` is reached by unsizing a fixed array, so the
                    // operand itself is NOT expected to be an unsized `[T]`
                    Some(Ty::Ref(_, t)) if !matches!(**t, Ty::Array(_) | Ty::DynTrait(..)) => Some((**t).clone()),
                    _ => None,
                };
                let t = self.check_expr(inner, inner_expected.as_ref(), env, ctx);
                if *mutable && self.expr_through_read_guard(inner) {
                    self.errors.push(TypeError {
                        message: "cannot `borrow mut` through a read guard: `RwLock::read` gives shared access only; take `write()` (Document 14 §9.5)".into(),
                        context: ctx.into(),
                    });
                }
                if *mutable && self.expr_through_shared(inner) {
                    self.errors.push(TypeError {
                        message: "cannot `borrow mut` through an `Rc`/`Arc`: it gives shared, immutable access (Document 6 §6)".into(),
                        context: ctx.into(),
                    });
                }
                // Phase 11b M6: a mutable borrow `&mut x` / `borrow mut x` needs a `mut` binding.
                if *mutable {
                    let mut root: &Expr = inner;
                    loop {
                        match root {
                            Expr::Paren(i) => root = i,
                            Expr::Field { expr, .. } | Expr::Index { expr, .. } => root = expr,
                            _ => break,
                        }
                    }
                    if let Expr::Ident(n) = root {
                        if env.is_immut(n) && !matches!(env.get(n), Some(Ty::Ref(..)) | Some(Ty::RawPtr(..))) {
                            self.errors.push(TypeError {
                                message: format!("cannot borrow `{}` as mutable: it is not declared `mut` (declare it with `let mut {}`)", n, n),
                                context: ctx.into(),
                            });
                        }
                    }
                }
                // Phase 11a: borrowing a fixed array where a slice `&[T]` is
                // expected is the (only) unsizing coercion, the array-to-slice view.
                if let (Some(Ty::Ref(_, want)), Ty::Fixed(have, _)) = (expected, &t) {
                    if let Ty::Array(w) = want.as_ref() {
                        if w == have {
                            return Ty::Ref(*mutable, want.clone());
                        }
                    }
                }
                Ty::Ref(*mutable, Box::new(t))
            }

            Expr::Await(inner) => {
                // Phase 12 M4 (Doc 12 §3, §11.4): `await` of a `Future<T>` or a `JoinHandle<T>` is a `T`
                self.awaited_chan = Some(inner.as_ref() as *const Expr as usize);
                let it = self.check_expr(inner, None, env, ctx);
                self.awaited_chan = None;
                let it = self.zonk(&it);
                let is_chan_op = self.chan_ops.contains(&(inner.as_ref() as *const Expr as usize));
                if !self.await_ok {
                    let why = self.await_why.clone();
                    self.errors.push(TypeError { message: why, context: ctx.into() });
                    return Ty::Unit;
                }
                if matches!(self.top_target(), Some(TargetView::Try)) {
                    self.errors.push(TypeError {
                        message: "`await` inside a `try` block is not supported: the block is lowered to a separate (non-async) function (Document 11 §3); `await` before the `try`, or put the `try` inside a helper".into(),
                        context: ctx.into(),
                    });
                    return Ty::Unit;
                }
                let result = match (future_item(&it), join_handle_item(&it)) {
                    _ if is_chan_op => it.clone(),
                    (Some(u), _) | (_, Some(u)) => u,
                    _ => {
                        if !ty_has_infer(&it) && it != Ty::Never {
                            self.errors.push(TypeError {
                                message: format!("cannot `await` a value of type `{}`: only a `Future<T>` (from an `async fn`) or a `JoinHandle<T>` (from `spawn`) can be awaited", it),
                                context: ctx.into(),
                            });
                        }
                        return Ty::Unit;
                    }
                };
                // what is alive across this suspension point decides whether the future is `Send`
                if let Some(key) = self.cur_async_fn.clone() {
                    let mut why: Option<String> = None;
                    for (n, t) in env.all_bindings() {
                        let t = self.zonk(&t);
                        if let Some(w) = self.not_send_reason(&t) {
                            why = Some(format!("{} (alive in `{}` across an `await` in `async fn {}`; Document 12 §11.7)", w, n, key));
                            break;
                        }
                    }
                    let dep = self.async_callee_key(inner);
                    let info = self.future_info.entry(key).or_default();
                    if info.not_send.is_none() {
                        info.not_send = why;
                    }
                    if let Some(d) = dep {
                        info.deps.push(d);
                    }
                }
                result
            }

            Expr::Throw(inner) => {
                // Document 11 §3.1: `throw <value>` inside a `try` block
                // is `return Err(<value>)` of the implicit wrapper -- so
                // the value's type is an error source for the block,
                // exactly like the error type of a `?`.
                let t = self.check_expr(inner, None, env, ctx);
                if !self.record_try_source(t) {
                    self.errors.push(TypeError {
                        message: "`throw` is only valid inside a `try` block (Document 11 §3.1); outside one, return `Err(..)` instead".into(),
                        context: ctx.into(),
                    });
                }
                Ty::Never
            }

            Expr::Return(inner) => {
                self.check_return(inner.as_deref(), env, ctx);
                Ty::Never
            }

            Expr::Yield(inner) => {
                self.check_yield(inner, env, ctx);
                Ty::Unit
            }

            // Constructs whose full semantic checking depends on later
            // phases (closures need capture/borrow analysis, Phase 6;
            // spawn/select/query/loops need their own domain checkers,
            // Phase 12/18/20/8) -- visited for sub-expression coverage
            // where cheap, but not fully type-checked here. Not silently
            // claimed as "checked".
            Expr::Closure(c) => self.check_closure(c, expected, env, ctx),
            Expr::Loop(loop_expr) => self.check_loop(loop_expr, expected, env, ctx),
            Expr::TryCatch { try_block, catch_var, catch_block } => {
                self.check_try_catch(expr as *const Expr as usize, try_block, catch_var, catch_block, expected, env, ctx)
            }
            Expr::Spawn(inner) => self.check_task_spawn(inner, "spawn", env, ctx),
            Expr::Select(arms) => self.check_select(expr as *const Expr as usize, arms, expected, env, ctx),
            Expr::Query(_)
            | Expr::Styled { .. } | Expr::Layout { .. }
            | Expr::ComponentChildren { .. } | Expr::EventHandler { .. } => {
                expected.cloned().unwrap_or(Ty::Unit)
            }
        }
    }


    /// Phase 12 M1 (Document 10 §4, §9.5): a closure is a value of function type `fn(A, B) -> R`.
    /// Parameter types come from annotations or from the expected `fn` type; the return type is
    /// the annotation, the expected `fn` type's, or inferred from the body. `return`, `?` and
    /// `throw` inside the body belong to the closure itself.
    fn check_closure(&mut self, c: &ClosureExpr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let exp_fn: Option<(Vec<Ty>, Ty)> = match expected.map(|e| self.zonk(e)) {
            Some(Ty::Fn(ps, r)) => Some((ps, *r)),
            Some(Ty::Ref(_, inner)) => match *inner {
                Ty::Fn(ps, r) => Some((ps, *r)),
                _ => None,
            },
            _ => None,
        };
        if let Some((ps, _)) = &exp_fn {
            if ps.len() != c.params.len() {
                self.errors.push(TypeError {
                    message: format!("closure takes {} parameter(s) but the expected function type `{}` has {}", c.params.len(), expected.unwrap(), ps.len()),
                    context: ctx.into(),
                });
            }
        }
        let mut inner_env = env.clone();
        inner_env.loop_depth += 1; // a closure may run many times
        inner_env.push();
        let mut param_tys: Vec<Ty> = Vec::new();
        for (i, (pat, ann)) in c.params.iter().enumerate() {
            let t = match (ann, exp_fn.as_ref().and_then(|(ps, _)| ps.get(i))) {
                (Some(a), _) => resolve_type(a),
                (None, Some(e)) => e.clone(),
                (None, None) => {
                    self.errors.push(TypeError {
                        message: "cannot infer the type of a closure parameter: annotate it (`|x: i32| ..`) or use the closure where a `fn(..) -> ..` type is expected (Document 10 §4.2, §9.5)".into(),
                        context: ctx.into(),
                    });
                    self.saw_unresolved = true;
                    Ty::Unit
                }
            };
            if let (Some(a), Some(e)) = (ann, exp_fn.as_ref().and_then(|(ps, _)| ps.get(i))) {
                let at = resolve_type(a);
                if &at != e && !ty_has_infer(e) {
                    self.errors.push(TypeError {
                        message: format!("closure parameter {} is annotated `{}` but the expected function type has `{}`", i + 1, at, e),
                        context: ctx.into(),
                    });
                }
            }
            self.bind_pattern(pat, &t, &mut inner_env, false);
            param_tys.push(t);
        }
        let known_ret: Option<Ty> = match (&c.return_type, &exp_fn) {
            (Some(r), _) => Some(resolve_type(r)),
            (None, Some((_, r))) => Some(r.clone()).filter(|r| !ty_has_infer(r)),
            _ => None,
        };
        if let (Some(r), Some((_, er))) = (&c.return_type, &exp_fn) {
            let r = resolve_type(r);
            if &r != er && !ty_has_infer(er) {
                self.errors.push(TypeError {
                    message: format!("closure return type `{}` does not match the expected function type's `{}`", r, er),
                    context: ctx.into(),
                });
            }
        }
        let saved_gen = self.cur_gen.take();
        let saved_await = (self.await_ok, std::mem::take(&mut self.await_why), self.cur_async_fn.take());
        self.await_ok = false;
        self.await_why = "`await` cannot be used inside a closure or a `spawn` block: only the body of an `async fn` can suspend (Document 12 §11.4); `await` before calling `spawn`, or `spawn` the future itself (`spawn f()`)".into();
        match &known_ret {
            Some(r) => self.prop_targets.push(PropTarget::FnRet(r.clone())),
            None => {
                self.prop_targets.push(PropTarget::Opaque);
                self.closure_ret_seen.push(None);
            }
        }
        let body_ty: Option<Ty> = match &c.body {
            ClosureBody::Expr(e) => Some(self.check_expr(e, known_ret.as_ref(), &mut inner_env, ctx)),
            ClosureBody::Block(b) => self.check_block(b, &mut inner_env, known_ret.as_ref(), ctx),
        };
        self.prop_targets.pop();
        self.cur_gen = saved_gen;
        self.await_ok = saved_await.0;
        self.await_why = saved_await.1;
        self.cur_async_fn = saved_await.2;
        let seen = if known_ret.is_none() { self.closure_ret_seen.pop().flatten() } else { None };
        let ret = match known_ret {
            Some(r) => {
                let bt = body_ty.clone().unwrap_or(Ty::Unit);
                let ok = bt == Ty::Never || bt == r || (ty_has_infer(&bt) || ty_has_infer(&r)) && self.unify_ty(&bt, &r);
                // a block without a tail whose every path returns/diverges was typed `!` above
                if !ok {
                    self.errors.push(TypeError {
                        message: format!("closure body has type `{}` but the closure's return type is `{}` (Document 10 §9.5)", bt, r),
                        context: ctx.into(),
                    });
                }
                r
            }
            None => match (body_ty, seen) {
                (Some(t), _) if t != Ty::Never => t,
                (_, Some(t)) => t,
                (Some(t), None) => t,
                (None, None) => Ty::Unit,
            },
        };
        Ty::Fn(param_tys, Box::new(ret))
    }

    /// Phase 8 (Document 9 §3): full loop-form type-checking. Prior to
    /// this phase `Expr::Loop` was entirely unchecked -- a loop body's
    /// contents (and everything nested inside it) were silently never
    /// visited by the type checker at all, regardless of loop form.
    fn check_loop(&mut self, loop_expr: &LoopExpr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        match loop_expr {
            LoopExpr::Loop { label, body } => {
                // Document 9 §3.1: `loop` is the one form that can
                // produce a value, via `break <value>;` — its overall
                // type is the common type of every `break <value>;`
                // that targets THIS loop specifically (Rule 5's "no
                // cross-branch guessing" applies here exactly as it
                // does to `match` arms: incompatible break-value types
                // are a compile error, not unioned). Collected via
                // `loop_frames` as `check_block` runs its one, normal
                // pass over `body` below — not a separate pre-pass, so
                // a type error inside a `break <value>;` expression is
                // reported exactly once, not twice.
                self.loop_frames.push(LoopFrame { label: label.clone(), collects_breaks: true, break_types: Vec::new() });
                env.push();
                env.loop_depth += 1;
                self.check_block(body, env, None, ctx);
                env.loop_depth -= 1;
                env.pop();
                let frame = self.loop_frames.pop().unwrap();
                let mut common = expected.cloned();
                for bty in frame.break_types {
                    match &common {
                        Some(c) if *c != bty => {
                            self.errors.push(TypeError {
                                message: format!(
                                    "`loop`'s `break` values have incompatible types: `{}` and `{}` (Document 5 rule 5, applied to Document 9 §3.1's loop-as-expression form)",
                                    c, bty
                                ),
                                context: ctx.into(),
                            });
                        }
                        None => common = Some(bty),
                        _ => {}
                    }
                }
                common.unwrap_or(Ty::Unit)
            }
            LoopExpr::While { label, cond, body } => {
                self.check_expr(cond, Some(&Ty::Bool), env, ctx);
                self.loop_frames.push(LoopFrame { label: label.clone(), collects_breaks: false, break_types: Vec::new() });
                env.push();
                env.loop_depth += 1;
                self.check_block(body, env, None, ctx);
                env.loop_depth -= 1;
                env.pop();
                self.loop_frames.pop();
                Ty::Unit
            }
            LoopExpr::For { label, pattern, iter, body } => {
                let iter_ty = self.check_expr(iter, None, env, ctx);
                self.loop_frames.push(LoopFrame { label: label.clone(), collects_breaks: false, break_types: Vec::new() });
                env.push();
                // Element-type inference is limited to what's directly
                // determinable without a real `Iterable` trait (that's
                // Document 16/Phase 16's `collections::iterator`, not
                // built yet): `[T]`/`[T; N]` unwrap to `T`; anything
                // else (including a `Range`, whose own `check_expr`
                // already returns the bare element type directly, e.g.
                // `0..10` checks as `i32` already, not a wrapped
                // "Range<i32>") is used as-is. This covers Document 9
                // §3.3's own two examples (`for i in 0..10`, and
                // element access via `collection.enumerate()`-style
                // iteration) without inventing a full trait-resolution
                // pass; anything genuinely needing `Iterable` dispatch
                // to know its element type is a documented gap, not a
                // silent wrong answer -- see PROGRESS.md.
                let elem_ty = match &iter_ty {
                    t if generator_item(t).is_some() => generator_item(t).unwrap(),
                    Ty::Array(elem) => (**elem).clone(),
                    other => other.clone(),
                };
                if let Pattern::Ident(name) | Pattern::Mut(name) = pattern {
                    env.insert(name.clone(), elem_ty);
                    if matches!(pattern, Pattern::Mut(_)) {
                        env.mark_mut(name);
                    }
                } else if !matches!(pattern, Pattern::Wildcard) {
                    // e.g. `for (a, b) in pairs()`: destructure the item
                    self.bind_pattern(pattern, &elem_ty, env, false);
                }
                env.loop_depth += 1;
                self.check_block(body, env, None, ctx);
                env.loop_depth -= 1;
                env.pop();
                self.loop_frames.pop();
                Ty::Unit
            }
            LoopExpr::DoWhile { body, cond } => {
                // No label slot on `DoWhile` at all (see the parser's
                // own note where labels are wired up) -- still pushes
                // a frame (label `None`) so an unlabeled `break`/
                // `continue` inside it is recognized as being inside
                // *some* loop.
                self.loop_frames.push(LoopFrame { label: None, collects_breaks: false, break_types: Vec::new() });
                env.push();
                env.loop_depth += 1;
                self.check_block(body, env, None, ctx);
                env.loop_depth -= 1;
                env.pop();
                self.check_expr(cond, Some(&Ty::Bool), env, ctx);
                self.loop_frames.pop();
                Ty::Unit
            }
        }
    }

    fn check_literal(&mut self, lit: &Literal, expected: Option<&Ty>, ctx: &str) -> Ty {
        match lit {
            Literal::Int(_) | Literal::IntHex(_) | Literal::IntOct(_) | Literal::IntBin(_) => {
                match expected {
                    // Rule 3: contextual/bidirectional inference -- an
                    // integer literal adopts a required numeric type.
                    Some(t) if ty_is_numeric(t) => t.clone(),
                    // Rule 2: literal defaulting -- untyped integer
                    // literal defaults to i32.
                    _ => Ty::I32,
                }
            }
            Literal::Float(text) => {
                // Document 2 §6.2: an explicit `f32`/`f64` suffix fixes the
                // literal's precision (Phase 10: it was previously ignored).
                if text.ends_with("f32") {
                    Ty::F32
                } else if text.ends_with("f64") {
                    Ty::F64
                } else {
                    match expected {
                        Some(t) if ty_is_float(t) => t.clone(),
                        _ => Ty::F64,
                    }
                }
            }
            Literal::Str(_) | Literal::RawStr(_) => Ty::StringTy,
            Literal::Char(_) => Ty::Char,
            Literal::Bool(_) => Ty::Bool,
            Literal::Null => {
                // Document 5 §2.6: `null` is only valid in unsafe/FFI
                // contexts -- Phase 3 doesn't yet track "is this
                // specific literal lexically inside an unsafe block"
                // as a separate flag threaded through `check_expr`
                // (that plumbing is straightforward but not added this
                // phase); instead, the concrete rule actually tested by
                // Document 5 §7 -- "`null` is not usable where an
                // `Option<T>` or plain `T` is expected in safe code" --
                // is enforced directly here: using `null` against any
                // expected type other than `Ty::Null` itself is an
                // error unconditionally, which correctly rejects every
                // safe-code use shown anywhere in Documents 1-24. This
                // is stricter than the full "safe code" carve-out (it
                // would also flag a hypothetical `unsafe { let x: i32 =
                // null; }`, which the language spec does intend to
                // permit) -- flagged as a known simplification, not
                // silently treated as complete unsafe-context support.
                if let Some(t @ Ty::RawPtr(..)) = expected {
                    if self.unsafe_depth > 0 {
                        return t.clone();
                    }
                    self.errors.push(TypeError {
                        message: "`null` as a raw pointer is only allowed inside an `unsafe` block (Document 5 §2.6 / Document 23 §17.9)".into(),
                        context: ctx.into(),
                    });
                    return t.clone();
                }
                if let Some(t) = expected {
                    if *t != Ty::Null {
                        self.errors.push(TypeError {
                            message: format!("`null` is not usable where `{}` is expected -- use `Option<T>` in safe code (Document 5 §2.6)", t),
                            context: ctx.into(),
                        });
                    }
                }
                Ty::Null
            }
        }
    }

    /// `expected` (Phase 11b-1, Document 5 rule 3): for arithmetic / bitwise operators
    /// the surrounding type flows into the left operand, so `let x: u8 = 200 + 55;`
    /// types the literals as `u8` instead of the default `i32`.
    fn check_binary_expected(&mut self, op: BinaryOp, lhs: &Expr, rhs: &Expr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let arith = matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod | BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Shl | BinaryOp::Shr | BinaryOp::Pow);
        let lhs_hint = match expected {
            Some(t) if arith && (ty_is_integer(t) || ty_is_float(t)) => Some(t),
            _ => None,
        };
        let lt = self.check_expr(lhs, lhs_hint, env, ctx);
        // For most arithmetic, passing `Some(&lt)` as rhs's expected
        // type lets a literal rhs (`x + 5`) adopt lt's type (rule 3).
        // But for generic-struct operands, a differently-shaped-but-
        // still-compatible rhs (`Matrix<f64,3,5>` against a
        // `Matrix<f64,2,3>` lhs, Document 8 §9's own valid case) is
        // exactly what needs to be *accepted* here -- passing `Some(&lt)`
        // would make the outer `check_expr` wrapper's blanket
        // compatibility check reject it before this function's own
        // dimension-aware logic below ever runs. So: only use `lt` as
        // an rhs hint when it isn't a generic-struct type.
        // Phase 10: for `a ?? b` the fallback `b` has the payload type of
        // `a` (`Option<T>`/`Result<T, _>` -> `T`), not `a`'s own type.
        let coalesce_hint: Option<Ty> = if op == BinaryOp::Coalesce {
            match &lt {
                Ty::OptionTy(inner) => Some((**inner).clone()),
                Ty::ResultTy(ok, _) => Some((**ok).clone()),
                _ => None,
            }
        } else {
            None
        };
        let rhs_hint = if op == BinaryOp::Coalesce {
            coalesce_hint.as_ref()
        } else if matches!(lt, Ty::Generic(..) | Ty::RawPtr(..)) {
            None
        } else {
            Some(&lt)
        };
        let rt = self.check_expr(rhs, rhs_hint, env, ctx);
        if arith && (matches!(lt, Ty::RawPtr(..)) || matches!(rt, Ty::RawPtr(..))) {
            self.errors.push(TypeError {
                message: format!("pointer arithmetic is not yet supported -- decided with the library that needs it (Document 23 §17.9 specifies none)"),
                context: ctx.into(),
            });
            return lt;
        }
        use BinaryOp::*;
        match op {
            Mul => {
                // Document 8 §8/§9: const-generic matrix multiplication
                // dimension check, when both operands are the same
                // generic struct. See `check_matrix_multiply`'s doc
                // comment for the scope/grounding of this special case.
                if let (Ty::Generic(ln, largs), Ty::Generic(rn, rargs)) = (&lt, &rt) {
                    if ln == rn {
                        let (ln, largs, rargs) = (ln.clone(), largs.clone(), rargs.clone());
                        return self.check_matrix_multiply(&ln, &largs, &rargs, ctx);
                    }
                }
                if lt != rt {
                    self.errors.push(TypeError {
                        message: format!("`Mul`: mismatched types `{}` and `{}` (Document 5 §6: no implicit coercion, use `as`)", lt, rt),
                        context: ctx.into(),
                    });
                }
                lt
            }
            Add | Sub | Div | Mod | Pow | BitAnd | BitOr | BitXor | Shl | Shr => {
                if lt != rt {
                    self.errors.push(TypeError {
                        message: format!("`{:?}`: mismatched types `{}` and `{}` (Document 5 §6: no implicit coercion, use `as`)", op, lt, rt),
                        context: ctx.into(),
                    });
                }
                lt
            }
            EqEq | NotEq | Lt | Gt | LtEq | GtEq => {
                if lt != rt {
                    self.errors.push(TypeError {
                        message: format!("comparison between mismatched types `{}` and `{}` (Document 5 §6)", lt, rt),
                        context: ctx.into(),
                    });
                }
                Ty::Bool
            }
            AndAnd | OrOr => {
                if lt != Ty::Bool {
                    self.errors.push(TypeError { message: format!("`&&`/`||` requires `bool`, found `{}`", lt), context: ctx.into() });
                }
                if rt != Ty::Bool {
                    self.errors.push(TypeError { message: format!("`&&`/`||` requires `bool`, found `{}`", rt), context: ctx.into() });
                }
                Ty::Bool
            }
            Coalesce => {
                match lt {
                    Ty::OptionTy(inner) => *inner,
                    Ty::ResultTy(ok, _) => *ok,
                    other => other,
                }
            }
        }
    }

    /// Document 8 §8/§9's const-generic matrix-multiplication dimension
    /// check: `Matrix<f64,2,3> * Matrix<f64,4,5>` must be rejected
    /// (3≠4), while `Matrix<f64,2,3> * Matrix<f64,3,5>` must be
    /// accepted and produce `Matrix<f64,2,5>`.
    ///
    /// FLAGGED, SCOPED INTERPRETATION: Mountain's spec doesn't define
    /// any general operator-overloading mechanism anywhere in Documents
    /// 1–24 (no trait-based `Mul` dispatch is described), so this is
    /// implemented as a direct, special-cased rule for `*` between two
    /// instances of the *same* generic struct carrying exactly two
    /// const-generic arguments — matching Document 8 §8's own
    /// `Matrix<T, const ROWS: usize, const COLS: usize>` declaration
    /// shape exactly, with the two const positions read positionally
    /// (first = rows-analog, second = cols-analog) per that
    /// declaration's literal parameter order. This is grounded directly
    /// in Document 8's own concrete struct declaration and §9's
    /// verification trace, not invented from nothing — but it is a
    /// narrow, name-and-shape-triggered rule, not a general arithmetic-
    /// on-generics mechanism. Needs explicit sign-off, same as every
    /// other flagged deviation.
    fn check_matrix_multiply(&mut self, name: &str, largs: &[GenericArg], rargs: &[GenericArg], ctx: &str) -> Ty {
        let const_values = |args: &[GenericArg]| -> Vec<i64> {
            args.iter().filter_map(|a| match a { GenericArg::Const(n) => Some(*n), _ => None }).collect()
        };
        let lconsts = const_values(largs);
        let rconsts = const_values(rargs);
        if lconsts.len() == 2 && rconsts.len() == 2 {
            let (l_rows, l_cols) = (lconsts[0], lconsts[1]);
            let (r_rows, r_cols) = (rconsts[0], rconsts[1]);
            if l_cols != r_rows {
                self.errors.push(TypeError {
                    message: format!(
                        "cannot multiply `{}` with column count {} by `{}` with row count {}: dimension mismatch (Document 8 §9)",
                        name, l_cols, name, r_rows
                    ),
                    context: ctx.into(),
                });
                return Ty::Generic(name.to_string(), largs.to_vec());
            }
            // Result shape is (l_rows, r_cols); rewrite the two const
            // positions in a copy of `largs` (which also carries the
            // element type argument in whichever position it declared),
            // preserving every non-const argument's position untouched.
            let mut result_args = largs.to_vec();
            let mut const_idx = 0;
            for a in result_args.iter_mut() {
                if let GenericArg::Const(n) = a {
                    *n = if const_idx == 0 { l_rows } else { r_cols };
                    const_idx += 1;
                }
            }
            return Ty::Generic(name.to_string(), result_args);
        }
        // Same struct name, but not this 2-const-param shape -- fall
        // back to ordinary strict equality of the full argument list.
        if largs != rargs {
            self.errors.push(TypeError {
                message: format!("`*`: mismatched generic arguments for `{}`", name),
                context: ctx.into(),
            });
        }
        Ty::Generic(name.to_string(), largs.to_vec())
    }

    /// If `expected` names an already-instantiated copy (`Holder$i32`) of the generic
    /// type `base`, that instance's name.
    fn inst_of(&self, expected: Option<&Ty>, base: &str) -> Option<String> {
        if let Some(Ty::Named(en)) = expected {
            if en.starts_with(&format!("{}$", base)) && (self.structs.contains_key(en.as_str()) || self.enums.contains_key(en.as_str())) {
                return Some(en.clone());
            }
        }
        None
    }

    // ---- inference variables (Doc 5 §4) ----------------------------------

    fn fresh_var(&mut self, msg: String, ctx: &str) -> Ty {
        self.infer.push(None);
        self.infer_info.push((msg, ctx.to_string()));
        Ty::Infer((self.infer.len() - 1) as u32)
    }

    /// Replaces every bound inference variable in `t` by its binding.
    fn zonk(&self, t: &Ty) -> Ty {
        match t {
            Ty::Infer(i) => match self.infer.get(*i as usize).and_then(|x| x.as_ref()) {
                Some(b) => self.zonk(b),
                None => t.clone(),
            },
            Ty::Array(i) => Ty::Array(Box::new(self.zonk(i))),
            Ty::Fixed(i, n) => Ty::Fixed(Box::new(self.zonk(i)), *n),
            Ty::SymFixed(i, e) => Ty::SymFixed(Box::new(self.zonk(i)), e.clone()),
            Ty::Tuple(v) => Ty::Tuple(v.iter().map(|x| self.zonk(x)).collect()),
            Ty::Ref(m, i) => Ty::Ref(*m, Box::new(self.zonk(i))),
            Ty::RawPtr(m, i) => Ty::RawPtr(*m, Box::new(self.zonk(i))),
            Ty::OptionTy(i) => Ty::OptionTy(Box::new(self.zonk(i))),
            Ty::ResultTy(o, e) => Ty::ResultTy(Box::new(self.zonk(o)), Box::new(self.zonk(e))),
            Ty::Fn(ps, r) => Ty::Fn(ps.iter().map(|x| self.zonk(x)).collect(), Box::new(self.zonk(r))),
            Ty::Assoc(b, n) => {
                let nb = self.zonk(b);
                lookup_assoc(&nb, n).unwrap_or_else(|| Ty::Assoc(Box::new(nb), n.clone()))
            }
            Ty::Generic(n, args) => Ty::Generic(n.clone(), args.iter().map(|a| match a {
                GenericArg::Type(x) => ty_garg(self.zonk(x)),
                c => c.clone(),
            }).collect()),
            other => other.clone(),
        }
    }

    /// Structural unification that binds inference variables. `false` = the types
    /// differ (nothing is reported here; the caller reports the mismatch).
    fn unify_ty(&mut self, a: &Ty, b: &Ty) -> bool {
        let a = self.zonk(a);
        let b = self.zonk(b);
        if a == b {
            return true;
        }
        match (&a, &b) {
            (Ty::Infer(i), _) => {
                if ty_mentions_var(&b, *i) { return false; }
                self.infer[*i as usize] = Some(b.clone());
                true
            }
            (_, Ty::Infer(j)) => {
                if ty_mentions_var(&a, *j) { return false; }
                self.infer[*j as usize] = Some(a.clone());
                true
            }
            (Ty::Array(x), Ty::Array(y)) | (Ty::OptionTy(x), Ty::OptionTy(y)) => self.unify_ty(x, y),
            (Ty::Fixed(x, n), Ty::Fixed(y, m)) if n == m => self.unify_ty(x, y),
            (Ty::SymFixed(x, e1), Ty::SymFixed(y, e2)) if e1 == e2 => self.unify_ty(x, y),
            (Ty::Ref(m1, x), Ty::Ref(m2, y)) if m1 == m2 => self.unify_ty(x, y),
            (Ty::RawPtr(m1, x), Ty::RawPtr(m2, y)) if m1 == m2 => self.unify_ty(x, y),
            (Ty::Tuple(xs), Ty::Tuple(ys)) if xs.len() == ys.len() => xs.iter().zip(ys.iter()).all(|(x, y)| self.unify_ty(x, y)),
            (Ty::ResultTy(o1, e1), Ty::ResultTy(o2, e2)) => self.unify_ty(o1, o2) && self.unify_ty(e1, e2),
            (Ty::Generic(n1, a1), Ty::Generic(n2, a2)) if n1 == n2 && a1.len() == a2.len() => {
                a1.iter().zip(a2.iter()).all(|(x, y)| match (x, y) {
                    (GenericArg::Type(x), GenericArg::Type(y)) => self.unify_ty(x, y),
                    (GenericArg::Const(x), GenericArg::Const(y)) => x == y,
                    (GenericArg::Type(x), GenericArg::Const(y)) | (GenericArg::Const(y), GenericArg::Type(x)) => self.unify_ty(x, &Ty::ConstVal(*y)),
                })
            }
            _ => false,
        }
    }

    /// Final pass of a program check: resolve every inference variable in the
    /// recorded type tables, report variables that nothing ever fixed (Doc 5 rule 6)
    /// and run the deferred bound checks.
    fn finalize_inference(&mut self) {
        if self.infer.is_empty() {
            return;
        }
        let keys: Vec<usize> = self.expr_types.keys().copied().collect();
        let mut unresolved: Vec<u32> = Vec::new();
        for k in keys {
            let z = self.zonk(&self.expr_types[&k].clone());
            collect_unbound(&z, &mut unresolved);
            self.expr_types.insert(k, z);
        }
        let ins: Vec<usize> = self.instances.keys().copied().collect();
        for k in ins {
            let (n, tys) = self.instances[&k].clone();
            let ztys: Vec<Ty> = tys.iter().map(|t| self.zonk(t)).collect();
            for z in &ztys { collect_unbound(z, &mut unresolved); }
            self.instances.insert(k, (n, ztys));
        }
        let mis: Vec<usize> = self.method_instances.keys().copied().collect();
        for k in mis {
            let (t, m, tys) = self.method_instances[&k].clone();
            let ztys: Vec<Ty> = tys.iter().map(|x| self.zonk(x)).collect();
            for z in &ztys { collect_unbound(z, &mut unresolved); }
            self.method_instances.insert(k, (t, m, ztys));
        }
        let tps: Vec<usize> = self.type_paths.keys().copied().collect();
        for k in tps {
            let z = self.zonk(&self.type_paths[&k].clone());
            collect_unbound(&z, &mut unresolved);
            self.type_paths.insert(k, z);
        }
        let tis: Vec<usize> = self.try_info.keys().copied().collect();
        for k in tis {
            let (a, b) = self.try_info[&k].clone();
            let (a, b) = (self.zonk(&a), self.zonk(&b));
            self.try_info.insert(k, (a, b));
        }
        unresolved.sort();
        unresolved.dedup();
        for v in unresolved {
            let (msg, ctx) = self.infer_info[v as usize].clone();
            self.errors.push(TypeError { message: msg, context: ctx });
        }
        let pend = std::mem::take(&mut self.pending_bounds);
        for (ty, tn, param, fname, ctx) in pend {
            let z = self.zonk(&ty);
            if ty_has_infer(&z) {
                continue; // already reported as ambiguous above
            }
            if !self.satisfies_bound(&z, &tn) {
                self.errors.push(TypeError {
                    message: format!("type `{}` does not satisfy bound `{}` required for generic parameter `{}` of `{}` (Document 8 §2/§3)", z, tn, param, fname),
                    context: ctx,
                });
            }
        }
    }

    /// Methods of `*const T` / `*mut T` (Document 23 §17.13). Everything except `isNull` needs `unsafe`.
    /// `Atomic<T>` may only hold the types of Document 14 §9.4.
    fn check_atomic_elem(&mut self, t: &Ty, ctx: &str) {
        if matches!(t, Ty::Infer(_)) || self.mentions_tparam(t) {
            return;
        }
        if !crate::atomics::elem_ok(t) {
            self.errors.push(TypeError {
                message: format!("`Atomic<{}>` does not exist: `Atomic<T>` is available for {} (Document 14 §9.4)", t, crate::atomics::ALLOWED),
                context: ctx.into(),
            });
        }
    }

    /// Methods of `Spinlock`, `Mutex<T>`, `RwLock<T>` (Document 14 §9.5). All take `borrow self`, so a lock in a
    /// `static`, behind an `Arc` or in a struct field works. The result is a guard (or `Option<guard>`).
    fn check_lock_method(&mut self, call_addr: usize, lock: &Ty, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        use crate::locks::{guard_of, spin_guard, write_guard_of};
        let (kind, elem) = match lock {
            Ty::Generic(n, a) => (n.as_str().to_string(), match a.first() { Some(GenericArg::Type(t)) => t.clone(), _ => Ty::Unit }),
            _ => ("Spinlock".to_string(), Ty::Unit),
        };
        let ret = match (kind.as_str(), name) {
            ("Mutex", "lock") => Some(guard_of("Mutex", &elem)),
            ("Mutex", "tryLock") => Some(Ty::OptionTy(Box::new(guard_of("Mutex", &elem)))),
            ("RwLock", "read") => Some(guard_of("RwLock", &elem)),
            ("RwLock", "write") => Some(write_guard_of(&elem)),
            ("RwLock", "tryRead") => Some(Ty::OptionTy(Box::new(guard_of("RwLock", &elem)))),
            ("RwLock", "tryWrite") => Some(Ty::OptionTy(Box::new(write_guard_of(&elem)))),
            ("Spinlock", "acquire") => Some(spin_guard()),
            _ => None,
        };
        for a in args {
            self.check_expr(&a.value, None, env, ctx);
        }
        let Some(ret) = ret else {
            let have = match kind.as_str() {
                "Mutex" => "lock, tryLock",
                "RwLock" => "read, write, tryRead, tryWrite",
                _ => "acquire",
            };
            self.errors.push(TypeError {
                message: format!("no method named `{}` on `{}`: the protected value is only reachable through a guard; the methods are {} (Document 14 §9.5)", name, lock, have),
                context: ctx.into(),
            });
            return Ty::Unit;
        };
        if !args.is_empty() {
            self.errors.push(TypeError { message: format!("`{}` takes no arguments, found {} (Document 14 §9.5)", name, args.len()), context: ctx.into() });
        }
        self.guard_exprs.insert(call_addr);
        ret
    }

    /// Methods of `Sender<T>` / `Receiver<T>` (Document 12 §11.13): `send`, `trySend`, `recv`, `tryRecv`, `clone`.
    fn check_chan_method(&mut self, call_addr: usize, is_tx: bool, handle: &Ty, elem: &Ty, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        let elem = self.zonk(elem);
        match (is_tx, name) {
            (true, "send" | "trySend") => {
                if args.len() != 1 {
                    self.errors.push(TypeError { message: format!("`{}` takes exactly one argument, the message, found {} (Document 12 §11.13)", name, args.len()), context: ctx.into() });
                    for a in args {
                        self.check_expr(&a.value, None, env, ctx);
                    }
                } else {
                    // a message of the wrong type is reported by the argument check itself (`expected T, found U`)
                    self.check_expr(&args[0].value, Some(&elem), env, ctx);
                }
            }
            (false, "recv" | "tryRecv") | (_, "clone") => {
                if !args.is_empty() {
                    self.errors.push(TypeError { message: format!("`{}` takes no arguments, found {} (Document 12 §11.13)", name, args.len()), context: ctx.into() });
                    for a in args {
                        self.check_expr(&a.value, None, env, ctx);
                    }
                }
            }
            _ => {
                for a in args {
                    self.check_expr(&a.value, None, env, ctx);
                }
                let have = if is_tx { "send, trySend, clone" } else { "recv, tryRecv, clone" };
                self.errors.push(TypeError {
                    message: format!("no method named `{}` on `{}`; the methods are {} (Document 12 §11.13)", name, handle, have),
                    context: ctx.into(),
                });
                return Ty::Unit;
            }
        }
        if matches!(name, "send" | "recv") {
            self.chan_ops.insert(call_addr);
            // inside an `async fn` the blocking forms are written with `await` (Document 12 §11.13 item 4)
            if self.cur_async_fn.is_some() && self.awaited_chan != Some(call_addr) {
                self.errors.push(TypeError {
                    message: format!("`{0}` blocks the worker: inside an `async fn` write `await {1}.{0}({2})`, which suspends the task instead (Document 12 §11.13)", name, if is_tx { "tx" } else { "rx" }, if is_tx { "v" } else { "" }),
                    context: ctx.into(),
                });
            }
        }
        match name {
            "send" | "trySend" => Ty::ResultTy(Box::new(Ty::Unit), Box::new(elem)),
            "recv" | "tryRecv" => Ty::OptionTy(Box::new(elem)),
            _ => handle.clone(),
        }
    }

    /// `select { case v = <-rx1: e1, case w = <-rx2: e2 }` (Document 12 §6.1, §11.13 item 5; Document 23 §9).
    /// Every arm waits on a `Receiver<T>` (behind references, `Box`, `Rc` or `Arc` is fine: the arm only borrows
    /// it) and binds an `Option<T>` (`None` = that channel is closed). The arms share one result type.
    fn check_select(&mut self, addr: usize, arms: &[SelectArm], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        self.chan_ops.insert(addr);
        if arms.is_empty() {
            self.errors.push(TypeError { message: "`select` needs at least one `case v = <-rx: expr` arm (Document 12 §6.1)".into(), context: ctx.into() });
            return Ty::Unit;
        }
        // inside an `async fn` the blocking form is written `await select { .. }` (Document 12 §11.13 items 4 and 5)
        if self.cur_async_fn.is_some() && self.awaited_chan != Some(addr) {
            self.errors.push(TypeError {
                message: "`select` blocks the worker: inside an `async fn` write `await select { .. }`, which suspends the task instead (Document 12 §11.13)".into(),
                context: ctx.into(),
            });
        }
        let mut common: Option<Ty> = expected.cloned();
        let mut all_diverge = true;
        for arm in arms {
            let ct = self.check_expr(&arm.channel_expr, None, env, ctx);
            let ct = self.zonk(&ct);
            let mut t = ct.clone();
            loop {
                match t {
                    Ty::Ref(_, i) => t = *i,
                    Ty::Generic(ref n, ref a) if matches!(n.as_str(), "Box" | "Rc" | "Arc") && !a.is_empty() => match &a[0] {
                        GenericArg::Type(x) => t = x.clone(),
                        _ => break,
                    },
                    _ => break,
                }
            }
            let elem = if crate::channels::is_chan(&t) && !crate::channels::is_sender(&t) {
                crate::channels::elem_of(&t)
            } else {
                if !ty_has_infer(&ct) && ct != Ty::Never {
                    let hint = if crate::channels::is_sender(&t) { " (a `Sender` cannot be waited on; there are no send arms in 1.0, Document 12 §11.13)" } else { "" };
                    self.errors.push(TypeError {
                        message: format!("a `select` arm waits on a `Receiver<T>` (`case v = <-rx: ..`), found `{}`{}", ct, hint),
                        context: ctx.into(),
                    });
                }
                None
            };
            let opt = Ty::OptionTy(Box::new(elem.clone().unwrap_or(Ty::Unit)));
            self.select_copy.insert(&arm.channel_expr as *const Expr as usize, self.is_copy_ty(&opt));
            env.push();
            match &arm.pattern {
                Pattern::Ident(_) | Pattern::Mut(_) | Pattern::Wildcard => self.bind_pattern(&arm.pattern, &opt, env, false),
                _ => self.errors.push(TypeError {
                    message: "a `select` arm binds the whole `Option<T>` to a name or `_` (`case v = <-rx: ..`); `match` on it inside the arm (Document 12 §11.13)".into(),
                    context: ctx.into(),
                }),
            }
            let body_ty = self.check_expr(&arm.body, common.as_ref(), env, ctx);
            env.pop();
            if body_ty == Ty::Never {
                continue;
            }
            all_diverge = false;
            match &common {
                Some(c) if *c != body_ty => self.errors.push(TypeError {
                    message: format!("`select` arms have incompatible types: `{}` and `{}` (Document 5 rule 5: no cross-branch guessing)", c, body_ty),
                    context: ctx.into(),
                }),
                None => common = Some(body_ty),
                _ => {}
            }
        }
        if all_diverge && common.is_none() {
            return Ty::Never;
        }
        common.unwrap_or(Ty::Unit)
    }

    /// Methods of `Atomic<T>` (Document 14 §9.4). All take `borrow self`.
    fn check_atomic_method(&mut self, et: &Ty, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        use crate::atomics::{parse_ordering, Ord5};
        self.check_atomic_elem(et, ctx);
        let is_bool = matches!(et, Ty::Bool);
        let is_ptr = matches!(et, Ty::RawPtr(..));
        // (number of value arguments, return type)
        let (nvals, ret): (usize, Ty) = match name {
            "load" => (0, et.clone()),
            "store" => (1, Ty::Unit),
            "swap" => (1, et.clone()),
            "fetchAdd" | "fetchSub" => {
                if is_bool || is_ptr {
                    self.errors.push(TypeError {
                        message: format!("`{}` is not available on `Atomic<{}>`: {} (Document 14 §9.4)", name, et, if is_bool { "`Atomic<bool>` has `fetchAnd`, `fetchOr` and `fetchXor` only" } else { "an `Atomic<*mut T>` has no arithmetic; use `compareAndSwap` on the address" }),
                        context: ctx.into(),
                    });
                }
                (1, et.clone())
            }
            "fetchAnd" | "fetchOr" | "fetchXor" => {
                if is_ptr {
                    self.errors.push(TypeError {
                        message: format!("`{}` is not available on `Atomic<{}>`: a pointer has no bit operations (Document 14 §9.4)", name, et),
                        context: ctx.into(),
                    });
                }
                (1, et.clone())
            }
            "compareAndSwap" => (2, Ty::ResultTy(Box::new(et.clone()), Box::new(et.clone()))),
            other => {
                self.errors.push(TypeError {
                    message: format!("no method named `{}` on `Atomic<{}>`; the methods are load, store, swap, fetchAdd, fetchSub, fetchAnd, fetchOr, fetchXor, compareAndSwap (Document 14 §9.4)", other, et),
                    context: ctx.into(),
                });
                for a in args {
                    self.check_expr(&a.value, None, env, ctx);
                }
                return Ty::Unit;
            }
        };
        if args.len() != nvals && args.len() != nvals + 1 {
            self.errors.push(TypeError {
                message: format!("`Atomic::{}` takes {} value argument(s) and an optional `Ordering`, found {} argument(s) (Document 14 §9.4)", name, nvals, args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
            return ret;
        }
        for a in &args[..nvals] {
            self.check_expr(&a.value, Some(et), env, ctx);
        }
        if args.len() == nvals + 1 {
            match parse_ordering(&args[nvals].value) {
                Err(m) => self.errors.push(TypeError { message: m, context: ctx.into() }),
                Ok(o) => {
                    if name == "load" && matches!(o, Ord5::Release | Ord5::AcqRel) {
                        self.errors.push(TypeError {
                            message: format!("`load` cannot use `Ordering::{}`: a load can only be Relaxed, Acquire or SeqCst, because it writes nothing to release (Document 14 §1.1)", o.name()),
                            context: ctx.into(),
                        });
                    }
                    if name == "store" && matches!(o, Ord5::Acquire | Ord5::AcqRel) {
                        self.errors.push(TypeError {
                            message: format!("`store` cannot use `Ordering::{}`: a store can only be Relaxed, Release or SeqCst, because it reads nothing to acquire (Document 14 §1.1)", o.name()),
                            context: ctx.into(),
                        });
                    }
                }
            }
        }
        ret
    }

    fn check_ptr_method(&mut self, recv: &Ty, mutable: bool, pointee: Ty, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        let (want, ret, needs_unsafe): (Vec<Ty>, Ty, bool) = match name {
            "isNull" => (vec![], Ty::Bool, false),
            "add" | "sub" => (vec![Ty::Usize], recv.clone(), true),
            "offset" => (vec![Ty::Isize], recv.clone(), true),
            "offsetFrom" => (vec![Ty::RawPtr(false, Box::new(pointee.clone()))], Ty::Isize, true),
            "read" => (vec![], pointee.clone(), true),
            "write" => {
                if !mutable {
                    self.errors.push(TypeError {
                        message: "`write` needs a `*mut T`: a `*const T` cannot be written through (Document 23 §17.13)".into(),
                        context: ctx.into(),
                    });
                }
                (vec![pointee.clone()], Ty::Unit, true)
            }
            other => {
                self.errors.push(TypeError {
                    message: format!("no method named `{}` on a raw pointer; the pointer methods are add, sub, offset, offsetFrom, isNull, read, write (Document 23 §17.13)", other),
                    context: ctx.into(),
                });
                for a in args {
                    self.check_expr(&a.value, None, env, ctx);
                }
                return Ty::Unit;
            }
        };
        if needs_unsafe && self.unsafe_depth == 0 {
            self.errors.push(TypeError {
                message: format!("the pointer method `{}` is only allowed inside an `unsafe` block (Document 23 §17.13)", name),
                context: ctx.into(),
            });
        }
        if args.len() != want.len() {
            self.errors.push(TypeError {
                message: format!("pointer method `{}` expects {} argument(s), found {} (Document 23 §17.13)", name, want.len(), args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
        } else {
            for (a, w) in args.iter().zip(want.iter()) {
                self.check_expr(&a.value, Some(w), env, ctx);
            }
        }
        ret
    }

    /// `copyNonOverlapping(src, dst, count)`, `copy(src, dst, count)`, `dropInPlace(p)` (Document 23 §17.13): `unsafe` only.
    fn check_ptr_intrinsic(&mut self, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        if self.unsafe_depth == 0 {
            self.errors.push(TypeError {
                message: format!("`{}` is only allowed inside an `unsafe` block (Document 23 §17.13)", name),
                context: ctx.into(),
            });
        }
        let arity = if name == "dropInPlace" { 1 } else { 3 };
        if args.len() != arity {
            self.errors.push(TypeError {
                message: format!("`{}` expects {} argument(s), found {} (Document 23 §17.13)", name, arity, args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
            return Ty::Unit;
        }
        if name == "dropInPlace" {
            let t = self.check_expr(&args[0].value, None, env, ctx);
            if !matches!(self.zonk(&t), Ty::RawPtr(true, _)) && t != Ty::Never {
                self.errors.push(TypeError { message: format!("`dropInPlace` takes a `*mut T`, found `{}` (Document 23 §17.13)", t), context: ctx.into() });
            }
            return Ty::Unit;
        }
        let st = self.check_expr(&args[0].value, None, env, ctx);
        let st = self.zonk(&st);
        let pointee = match &st {
            Ty::RawPtr(_, p) => (**p).clone(),
            Ty::Never => return Ty::Unit,
            other => {
                self.errors.push(TypeError { message: format!("`{}` takes a pointer as its first argument (`*const T`), found `{}` (Document 23 §17.13)", name, other), context: ctx.into() });
                return Ty::Unit;
            }
        };
        self.check_expr(&args[1].value, Some(&Ty::RawPtr(true, Box::new(pointee))), env, ctx);
        self.check_expr(&args[2].value, Some(&Ty::Usize), env, ctx);
        Ty::Unit
    }

    /// `alloc(size, align) -> *mut u8` / `dealloc(ptr, size, align)` (Document 23 §17.9):
    /// free functions, usable only inside `unsafe`.
    fn check_alloc_intrinsic(&mut self, name: &str, args: &[Arg], env: &mut Env, ctx: &str) -> Ty {
        if self.unsafe_depth == 0 {
            self.errors.push(TypeError {
                message: format!("`{}` is only allowed inside an `unsafe` block (Document 23 §17.9)", name),
                context: ctx.into(),
            });
        }
        let ptr = Ty::RawPtr(true, Box::new(Ty::U8));
        let want: Vec<Ty> = if name == "alloc" { vec![Ty::Usize, Ty::Usize] } else { vec![ptr.clone(), Ty::Usize, Ty::Usize] };
        if args.len() != want.len() {
            self.errors.push(TypeError {
                message: format!("`{}` expects {} argument(s), found {} (Document 23 §17.9)", name, want.len(), args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
        } else {
            for (a, w) in args.iter().zip(want.iter()) {
                self.check_expr(&a.value, Some(w), env, ctx);
            }
        }
        if name == "alloc" { ptr } else { Ty::Unit }
    }

    /// Doc 23 §17.9 cast table for pointers: pointer<->pointer, reference->raw pointer
    /// (`&T`->`*const T`, `&mut T`->`*mut T`/`*const T`), pointer<->`usize`/`isize`.
    /// Everything else involving a raw pointer is an error.
    fn check_pointer_cast(&mut self, src: &Ty, dst: &Ty, ctx: &str) {
        let involves = matches!(src, Ty::RawPtr(..)) || matches!(dst, Ty::RawPtr(..));
        if !involves {
            return;
        }
        let ok = match (src, dst) {
            (Ty::RawPtr(..), Ty::RawPtr(..)) => true,
            (Ty::RawPtr(..), Ty::Usize | Ty::Isize) | (Ty::Usize | Ty::Isize, Ty::RawPtr(..)) => true,
            (Ty::Ref(false, _), Ty::RawPtr(false, _)) => true,
            (Ty::Ref(true, _), Ty::RawPtr(..)) => true,
            (Ty::Null, Ty::RawPtr(..)) => self.unsafe_depth > 0,
            _ => false,
        };
        if !ok {
            let hint = match (src, dst) {
                (Ty::Ref(false, _), Ty::RawPtr(true, _)) => " (a shared `&T` cannot become `*mut T`)",
                (Ty::Null, _) => " (`null` as a raw pointer needs `unsafe`)",
                (_, Ty::RawPtr(..)) => " (integers convert to pointers only via `usize`/`isize`)",
                _ => " (pointers convert to integers only via `usize`/`isize`)",
            };
            self.errors.push(TypeError {
                message: format!("invalid cast from `{}` to `{}`{} (Document 23 §17.9)", src, dst, hint),
                context: ctx.into(),
            });
        }
    }

    /// Does `ty` implement the trait `tr` with exactly the trait arguments `targs` (`dyn Source<i32>`)?
    fn satisfies_dyn(&self, ty: &Ty, tr: &str, targs: &[Ty]) -> bool {
        if !self.traits.contains_key(tr) {
            return false;
        }
        if targs.is_empty() {
            return self.satisfies_bound(ty, tr);
        }
        let Some(key) = ty_lookup_name(ty) else { return false };
        if let Ty::Generic(gn, gargs) = ty {
            if let Some(imps) = self.generic_impls.get(gn) {
                if imps.iter().any(|i| i.trait_name.as_deref() == Some(tr) && i.trait_args == targs && self.impl_subst(i, gargs).is_some()) {
                    return true;
                }
            }
        }
        self.impls_by_type.get(&key).map(|impls| impls.iter().any(|r| r.trait_name.as_deref() == Some(tr) && r.trait_args == targs)).unwrap_or(false)
    }

    /// The auto-trait bits (`1` = Send, `2` = Sync) that `ty` can promise; used to check
    /// `dyn T + Send` / `+ Sync` coercions (a type must satisfy every bound it is coerced to).
    fn auto_bits_ok(&self, ty: &Ty, bits: u8) -> bool {
        let mut seen = std::collections::HashSet::new();
        if bits & 1 != 0 && self.auto_trait_walk(ty, true, &mut seen).is_some() {
            return false;
        }
        let mut seen = std::collections::HashSet::new();
        !(bits & 2 != 0 && self.auto_trait_walk(ty, false, &mut seen).is_some())
    }

    /// May a value of type `actual` be used where the trait-object type `exp` is expected?
    /// Allowed: a concrete type to `dyn T` (it must implement `T<args>` and satisfy each `+ Send`/`+ Sync`),
    /// and dropping auto-trait bits (`dyn T + Send` -> `dyn T`); never adding them.
    fn dyn_coercible(&self, actual: &Ty, exp: &Ty) -> bool {
        // the pointer kinds that can hold a trait object: (constructor name, pointee, whole type)
        let ptr_inner = |t: &Ty| -> Option<(String, Ty)> {
            match t {
                Ty::Generic(n, a) if matches!(n.as_str(), "Box" | "Rc" | "Arc" | "Weak") && !a.is_empty() => match &a[0] {
                    GenericArg::Type(i) => Some((n.clone(), i.clone())),
                    _ => None,
                },
                _ => None,
            }
        };
        // everything after the pointee (`Box`'s allocator, `Weak`'s `Rc`/`Arc` selector) must agree
        let tail_of = |t: &Ty| -> Vec<GenericArg> {
            match t {
                Ty::Generic(_, a) => a.iter().skip(1).cloned().collect(),
                _ => Vec::new(),
            }
        };
        let dyn_to_dyn = |t2: &str, a2: &[Ty], b2: u8, tr: &str, targs: &[Ty], eb: u8| t2 == tr && a2 == targs && (b2 & eb) == eb;
        match (actual, exp) {
            (Ty::Ref(am, a), Ty::Ref(em, e)) => {
                if *em && !*am {
                    return false;
                }
                let Ty::DynTrait(tr, targs, eb) = &**e else { return false };
                match &**a {
                    Ty::DynTrait(t2, a2, b2) => dyn_to_dyn(t2, a2, *b2, tr, targs, *eb),
                    other => match ptr_inner(other) {
                        Some((n, Ty::DynTrait(t2, a2, b2))) if n == "Box" => dyn_to_dyn(&t2, &a2, b2, tr, targs, *eb),
                        Some(_) => false,
                        None => self.satisfies_dyn(other, tr, targs) && self.auto_bits_ok(other, *eb),
                    },
                }
            }
            _ => match (ptr_inner(actual), ptr_inner(exp)) {
                (Some((an, c)), Some((en, Ty::DynTrait(tr, targs, eb)))) => {
                    if an != en || tail_of(actual) != tail_of(exp) {
                        return false;
                    }
                    match &c {
                        Ty::DynTrait(t2, a2, b2) => dyn_to_dyn(t2, a2, *b2, &tr, &targs, eb),
                        _ => self.satisfies_dyn(&c, &tr, &targs) && self.auto_bits_ok(&c, eb),
                    }
                }
                // a concrete VALUE where an owned `dyn Trait` is expected: boxed implicitly (Doc 5 sub-typing via trait objects)
                (None, Some((en, Ty::DynTrait(tr, targs, eb)))) if en == "Box" => {
                    tail_of(exp).is_empty()
                        && !matches!(actual, Ty::Ref(..) | Ty::Infer(_) | Ty::Never | Ty::Unit | Ty::DynTrait(..) | Ty::RawPtr(..))
                        && !matches!(actual, Ty::Generic(n, _) if matches!(n.as_str(), "Box" | "Rc" | "Arc" | "Weak"))
                        && self.satisfies_dyn(actual, &tr, &targs)
                        && self.auto_bits_ok(actual, eb)
                }
                _ => false,
            },
        }
    }

    /// A precise reason why `actual` cannot coerce to the trait-object type `exp` (used in the error text).
    fn dyn_mismatch_reason(&self, actual: &Ty, exp: &Ty) -> Option<String> {
        let inner = |t: &Ty| -> Option<Ty> {
            match t {
                Ty::Generic(n, a) if matches!(n.as_str(), "Box" | "Rc" | "Arc" | "Weak") && !a.is_empty() => match &a[0] {
                    GenericArg::Type(i) => Some(i.clone()),
                    _ => None,
                },
                Ty::Ref(_, i) => Some((**i).clone()),
                other => Some(other.clone()),
            }
        };
        let Some(Ty::DynTrait(tr, targs, eb)) = inner(exp) else { return None };
        let c = inner(actual)?;
        if let Ty::DynTrait(t2, a2, b2) = &c {
            if *t2 != tr || *a2 != targs {
                return Some(format!("`{}` is a different trait object type", c));
            }
            if b2 & eb != eb {
                let missing = if eb & 1 != 0 && b2 & 1 == 0 { "Send" } else { "Sync" };
                return Some(format!("`{}` does not promise `{}`: a trait object can drop `+ Send`/`+ Sync` but never gain them", c, missing));
            }
            return None;
        }
        if !self.satisfies_dyn(&c, &tr, &targs) {
            return Some(format!("`{}` does not implement `{}`", c, crate::types::trait_label(&tr, &targs)));
        }
        let mut seen = std::collections::HashSet::new();
        if eb & 1 != 0 {
            if let Some((_, why)) = self.auto_trait_walk(&c, true, &mut seen) {
                return Some(format!("`{}` is not `Send`, so it cannot become `{}`: {}", c, exp_dyn_name(&tr, &targs, eb), why));
            }
        }
        let mut seen = std::collections::HashSet::new();
        if eb & 2 != 0 {
            if let Some((_, why)) = self.auto_trait_walk(&c, false, &mut seen) {
                return Some(format!("`{}` is not `Sync`, so it cannot become `{}`: {}", c, exp_dyn_name(&tr, &targs, eb), why));
            }
        }
        None
    }

    fn check_compatible(&mut self, actual: &Ty, expected: Option<&Ty>, ctx: &str) {
        // `!` (Document 5 §2.5) is the bottom type: an expression that
        // never produces a value (`panic(..)`, `return ..`, `throw ..`)
        // is compatible with any expected type.
        if *actual == Ty::Never {
            return;
        }
        if let Some(exp) = expected {
            // A string literal is a `&str` (Document 5 §2.4: `str`/`&str` is the borrowed view).
            if let (Ty::StringTy, Ty::Ref(false, e)) = (actual, exp) {
                if **e == Ty::Str {
                    return;
                }
            }
            // `borrow mut x` may be passed where a shared `borrow x` is expected.
            if let (Ty::Ref(true, a), Ty::Ref(false, e)) = (actual, exp) {
                if a == e {
                    return;
                }
            }
            // Doc 23 §17.9: `*mut T` -> `*const T` is the only implicit pointer conversion.
            if let (Ty::RawPtr(true, a), Ty::RawPtr(false, e)) = (actual, exp) {
                if a == e {
                    return;
                }
            }
            if actual != exp {
                let extra = self.dyn_mismatch_reason(actual, exp).map(|r| format!(": {}", r)).unwrap_or_default();
                self.errors.push(TypeError {
                    message: format!("expected `{}`, found `{}`{} (Document 5 §6: no implicit coercion, use `as`)", exp, actual, extra),
                    context: ctx.into(),
                });
            }
        }
    }

    fn check_if(&mut self, if_expr: &IfExpr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        self.check_expr(&if_expr.cond, Some(&Ty::Bool), env, ctx);
        // C1: deferred initialisation is tracked per path (then / else).
        let before = env.deferred_snapshot();
        let then_ty = self.check_block(&if_expr.then_block, env, expected, ctx).unwrap_or(Ty::Unit);
        let after_then = env.deferred_snapshot();
        env.deferred_restore(&before);
        let r = self.check_if_else(if_expr, expected, env, ctx, then_ty);
        env.deferred_merge(&after_then);
        r
    }

    fn check_if_else(&mut self, if_expr: &IfExpr, expected: Option<&Ty>, env: &mut Env, ctx: &str, then_ty: Ty) -> Ty {
        match &if_expr.else_branch {
            Some(ElseBranch::Block(b)) => {
                // Phase 9: a diverging (`!`) branch contributes no value,
                // so it neither constrains nor conflicts with the other.
                let else_expected = if then_ty == Ty::Never { expected } else { Some(&then_ty) };
                let else_ty = self.check_block(b, env, else_expected, ctx).unwrap_or(Ty::Unit);
                if then_ty == Ty::Never {
                    return else_ty;
                }
                if else_ty == Ty::Never {
                    return then_ty;
                }
                // Rule 5: no cross-branch guessing -- both arms of an
                // if-expression must agree; the compiler never
                // synthesizes a union/common-supertype.
                if else_ty != then_ty {
                    self.errors.push(TypeError {
                        message: format!(
                            "`if`/`else` branches have incompatible types: `{}` and `{}` (Document 5 rule 5: no cross-branch guessing)",
                            then_ty, else_ty
                        ),
                        context: ctx.into(),
                    });
                }
            }
            Some(ElseBranch::If(inner)) => {
                let else_expected = if then_ty == Ty::Never { expected } else { Some(&then_ty) };
                let else_ty = self.check_if(inner, else_expected, env, ctx);
                if then_ty == Ty::Never {
                    return else_ty;
                }
                if else_ty == Ty::Never {
                    return then_ty;
                }
                if else_ty != then_ty {
                    self.errors.push(TypeError {
                        message: format!(
                            "`if`/`else if` branches have incompatible types: `{}` and `{}` (Document 5 rule 5)",
                            then_ty, else_ty
                        ),
                        context: ctx.into(),
                    });
                }
            }
            None => {
                // Document 9 §1.2: an `if` without a matching `else`
                // cannot be used as a value-producing expression --
                // Phase 3 doesn't yet distinguish statement-position
                // from expression-position `if` (that requires threading
                // "is this result actually used" through the caller),
                // so this isn't separately enforced yet; flagged rather
                // than silently claimed as checked.
            }
        }
        then_ty
    }

    fn check_match(&mut self, match_expr: &MatchExpr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let saved_unresolved = std::mem::replace(&mut self.saw_unresolved, false);
        let scrutinee_ty = self.check_expr(&match_expr.scrutinee, None, env, ctx);
        // Phase 9: a scrutinee whose type could not be resolved (an
        // unmodeled stdlib call, e.g. Document 24 §5's `match rx.recv()
        // { Ok(..) => .., Err(_) => .. }`) is typed `()`. To the
        // exhaustiveness checker `()` is an unenumerable domain, so any
        // constructor-only match over it would be reported non-exhaustive
        // -- a false positive on valid code. Skip the check in exactly
        // that case, the same "unresolved => stay silent" convention used
        // everywhere else in this checker.
        let scrutinee_unresolved = scrutinee_ty == Ty::Unit && self.saw_unresolved;
        // Matching through a reference (`match head` with `head: borrow T`, or `match n.next` with
        // `n: borrow Node`): the patterns match the referent; owning bindings become `&Field`.
        let (scrut_inner, by_ref) = match &scrutinee_ty {
            Ty::Ref(_, i) if !matches!(**i, Ty::Array(_) | Ty::Str) => ((**i).clone(), true),
            other => (other.clone(), self.expr_behind_ref(&match_expr.scrutinee)),
        };
        if by_ref {
            self.match_by_ref.insert(match_expr as *const MatchExpr as usize);
        }
        let scrutinee_ty = scrut_inner.clone();
        self.saw_unresolved = saved_unresolved || self.saw_unresolved;
        // Phase 8 (Document 9 §2.5 / Document 17 §4.5): real
        // pattern-matrix exhaustiveness checking, not a heuristic --
        // see `exhaustive.rs`'s module doc for the algorithm and its
        // scope. `enum_table`/`struct_table` are rebuilt from
        // `self.enums`/`self.structs` each call rather than cached:
        // counts are small, this keeps `exhaustive.rs` fully decoupled
        // from `EnumShape`/`StructShape`'s own layout, and `check_match`
        // isn't a hot path relative to the rest of type-checking.
        // `struct_table` only includes tuple structs (`is_tuple`) --
        // Document 9 §2.4's own `Point(x, y)` shape -- since a
        // named-field struct has no corresponding `Pattern` variant to
        // ever be looked up against anyway.
        let enum_table: crate::exhaustive::EnumTable = self
            .enums
            .iter()
            .map(|(name, shape)| (name.clone(), shape.variants.as_slice()))
            .collect();
        let struct_table: crate::exhaustive::StructTable = self
            .structs
            .iter()
            .filter(|(_, shape)| shape.is_tuple)
            .map(|(name, shape)| (name.clone(), shape.fields.iter().map(|(_, ty)| ty.clone()).collect()))
            .collect();
        if !scrutinee_unresolved {
            if let Err(message) = crate::exhaustive::check_exhaustiveness(&scrutinee_ty, &match_expr.arms, &enum_table, &struct_table) {
                self.errors.push(TypeError { message, context: ctx.into() });
            }
        }
        let mut common: Option<Ty> = expected.cloned();
        let mut saw_arm = false;
        let mut all_arms_diverge = true;
        let arms_before = env.deferred_snapshot();
        let mut arms_merged = arms_before.clone();
        for arm in &match_expr.arms {
            env.deferred_restore(&arms_before);
            env.push();
            // Phase 9: pattern-introduced bindings are now distributed
            // against the scrutinee's type for the shapes Document 11
            // needs (`Ok(v)`/`Err(e)`/`Some(x)`/`None`) and, by the same
            // table lookup, user enum variants, tuples and tuple structs
            // (see `bind_pattern`). `let`-destructuring is still the
            // Phase 3 gap (only plain identifiers bind there).
            for pat in &arm.patterns {
                if pattern_has_array(pat) {
                    self.errors.push(TypeError {
                        message: "array patterns are not yet supported (Document 25 §2.5 does not schedule them; proposed with the Phase 16 slice work)".into(),
                        context: ctx.into(),
                    });
                }
                self.bind_pattern(pat, &scrut_inner, env, by_ref);
            }
            if let Some(guard) = &arm.guard {
                self.check_expr(guard, Some(&Ty::Bool), env, ctx);
            }
            let arm_ty = match &arm.body {
                MatchArmBody::Expr(e) => self.check_expr(e, common.as_ref(), env, ctx),
                MatchArmBody::Block(b) => self.check_block(b, env, common.as_ref(), ctx).unwrap_or(Ty::Unit),
            };
            env.pop();
            arms_merged_or(&mut arms_merged, &env.deferred_snapshot());
            saw_arm = true;
            // Phase 9: an arm of type `!` (`panic(..)`, `return ..`)
            // contributes no value and can't conflict (Document 9 §2.3's
            // own `n if n < 0 => panic("invalid age")` example).
            if arm_ty == Ty::Never {
                continue;
            }
            all_arms_diverge = false;
            match &common {
                Some(c) if *c != arm_ty => {
                    // Rule 5 again, for `match`: Document 5 §7's own
                    // explicit verification case (one arm `i32`, another
                    // `String`) -- rejected, not unioned.
                    self.errors.push(TypeError {
                        message: format!(
                            "`match` arms have incompatible types: `{}` and `{}` (Document 5 rule 5: no cross-branch guessing)",
                            c, arm_ty
                        ),
                        context: ctx.into(),
                    });
                }
                None => common = Some(arm_ty),
                _ => {}
            }
        }
        env.deferred_restore(&arms_merged);
        if saw_arm && all_arms_diverge && common.is_none() {
            return Ty::Never;
        }
        common.unwrap_or(Ty::Unit)
    }

    fn check_struct_lit(&mut self, name: &str, fields: &[(String, Expr)], has_spread: bool, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let self_name = self.self_type.as_ref().map(|t| t.to_string());
        let name: &str = if name == "Self" { self_name.as_deref().unwrap_or(name) } else { name };
        let Some(shape) = self.structs.get(name).cloned() else {
            self.errors.push(TypeError {
                message: format!("undefined struct `{}`", name),
                context: ctx.into(),
            });
            return Ty::Named(name.to_string());
        };

        // Document 5 rule 1 (explicit annotation wins), applied to
        // generic struct literals: if `expected` names this same
        // generic struct with concrete args (e.g. `let p: Pair<i32,
        // String> = Pair { first: 1, second: "x" };`), substitute those
        // concrete types for the struct's own `TypeParam` placeholders
        // before checking each field, and use `expected`'s args as the
        // literal's own resolved type. Without a matching annotation,
        // Phase 5 doesn't infer generic args from field values alone
        // (that would need real unification across every field) —
        // falls back to `Ty::Named(name)`, a known, flagged
        // simplification rather than a silent wrong answer.
        // Phase 11b-2 (Doc 5 rules 3/4/6): with no matching annotation, infer
        // the type arguments of a generic struct from its field values.
        let expected_matches = matches!(expected, Some(Ty::Generic(en, ea)) if en == name && ea.len() == shape.generics.len());
        if !shape.generics.is_empty() && !expected_matches {
            let mut s2: HashMap<String, Ty> = HashMap::new();
            let mut provided = std::collections::HashSet::new();
            for (fname, fval) in fields {
                provided.insert(fname.as_str());
                match shape.fields.iter().find(|(n, _)| n == fname) {
                    Some((_, ft)) => {
                        let exp_ft = if format!("{:?}", ft).contains("TypeParam") { None } else { Some(ft) };
                        let at = self.check_expr(fval, exp_ft, env, ctx);
                        unify_infer(ft, &at, &mut s2);
                    }
                    None => self.errors.push(TypeError { message: format!("struct `{}` has no field `{}`", name, fname), context: ctx.into() }),
                }
            }
            if !has_spread {
                for (fname, _) in &shape.fields {
                    if !provided.contains(fname.as_str()) {
                        self.errors.push(TypeError { message: format!("missing field `{}` in struct literal for `{}`", fname, name), context: ctx.into() });
                    }
                }
            }
            let mut targs = Vec::new();
            for g in &shape.generics {
                let (gn, is_const) = match g {
                    GenericParam::Type { name: gn, .. } => (gn, false),
                    GenericParam::Const { name: gn, .. } => (gn, true),
                };
                match s2.get(gn) {
                    Some(t) => targs.push(ty_garg(t.clone())),
                    None if is_const => {
                        self.errors.push(TypeError { message: format!("cannot infer const generic parameter `{}` of `{}`; add a type annotation such as `{}<.., 4>` (Document 5 rule 6)", gn, name, name), context: ctx.into() });
                        targs.push(GenericArg::Const(0));
                    }
                    None => {
                        let v = self.fresh_var(format!("cannot infer type parameter `{}` of `{}`; add a type annotation (Document 5 rule 6)", gn, name), ctx);
                        targs.push(GenericArg::Type(v));
                    }
                }
            }
            return Ty::Generic(name.to_string(), targs);
        }
        let (subst, result_ty) = if !shape.generics.is_empty() {
            match expected {
                Some(Ty::Generic(en, eargs)) if en == name && eargs.len() == shape.generics.len() => {
                    let subst: HashMap<String, Ty> = generic_subst(&shape.generics, eargs);
                    (subst, Ty::Generic(name.to_string(), eargs.clone()))
                }
                _ => (HashMap::new(), Ty::Named(name.to_string())),
            }
        } else {
            (HashMap::new(), Ty::Named(name.to_string()))
        };

        // A field whose length depends on a const parameter (`data: [T; ROWS * COLS]`) is
        // checked here for its element type only; the exact length is verified on the
        // instantiated copy, where the length is a number (Doc 8 §8).
        let declared: HashMap<String, Ty> = shape.fields.iter()
            .map(|(n, t)| {
                let s = substitute_type_params(t, &subst);
                let s = match (t, s) {
                    (Ty::SymFixed(..), Ty::Fixed(e, _)) => Ty::Array(e),
                    (_, s) => s,
                };
                (n.clone(), s)
            })
            .collect();
        let mut provided = std::collections::HashSet::new();
        for (fname, fval) in fields {
            provided.insert(fname.as_str());
            match declared.get(fname.as_str()) {
                Some(ft) => { self.check_expr(fval, Some(ft), env, ctx); }
                None => {
                    self.errors.push(TypeError {
                        message: format!("struct `{}` has no field `{}`", name, fname),
                        context: ctx.into(),
                    });
                }
            }
        }
        if !has_spread {
            // Document 7 §2.2: every field must be explicitly
            // initialized unless a `..` spread is present.
            for (fname, _) in &shape.fields {
                if !provided.contains(fname.as_str()) {
                    self.errors.push(TypeError {
                        message: format!("missing field `{}` in struct literal for `{}`", fname, name),
                        context: ctx.into(),
                    });
                }
            }
        }
        result_ty
    }

    /// Resolves a method call against a receiver's static type. Two
    /// dispatch modes, per Document 7 §4.4/§4.5 and this phase's exit
    /// criteria:
    /// - **Static dispatch** (`Ty::Named`): search every `impl` block
    ///   registered for that concrete type (inherent *and* trait impls
    ///   both contribute) for a matching method name. This is what
    ///   "static/monomorphized, zero-cost" dispatch means at the
    ///   type-checking level — the exact concrete implementation is
    ///   known here, at compile time, not deferred to a vtable.
    /// - **Dynamic dispatch** (`Ty::DynTrait`): resolve against the
    ///   *trait's own* declared signature instead of any concrete
    ///   `impl` — correct, because with `dyn Trait` the concrete
    ///   implementing type isn't known until runtime (Document 7 §4.5:
    ///   "resolved via vtable lookup at runtime"); statically, all that
    ///   can be verified is that the trait itself declares a method with
    ///   this name and signature.
    /// Checks whether a concrete type satisfies a named trait bound
    /// (Document 8 §2/§3), by looking up whether any registered `impl`
    /// of that trait exists for the type's canonical name — the same
    /// registry (`impls_by_type`) Phase 4 built, reused here rather
    /// than duplicated. Works for both user-declared structs/enums and
    /// primitives (`impl Comparable for i32` registers under the key
    /// `"i32"`, matching how `parse_type_ref` already lexes primitive
    /// type names as plain identifiers — see Phase 1's design note).
    // ==================================================================
    // Phase 9 — Error handling (Document 11)
    // ==================================================================

    /// Owned snapshot of the innermost propagation target.
    fn top_target(&self) -> Option<TargetView> {
        match self.prop_targets.last() {
            Some(PropTarget::FnRet(t)) => Some(TargetView::Fn(t.clone())),
            Some(PropTarget::Try(_)) => Some(TargetView::Try),
            Some(PropTarget::Opaque) => Some(TargetView::Opaque),
            None => None,
        }
    }

    fn top_is_opaque(&self) -> bool {
        matches!(self.prop_targets.last(), Some(PropTarget::Opaque))
    }

    /// If the innermost target is a `try` block, records `ty` as one of
    /// its error sources and returns true; otherwise returns false.
    fn record_try_source(&mut self, ty: Ty) -> bool {
        if let Some(PropTarget::Try(frame)) = self.prop_targets.last_mut() {
            frame.err_sources.push(ty);
            true
        } else {
            false
        }
    }

    fn mark_try_opaque(&mut self) {
        if let Some(PropTarget::Try(frame)) = self.prop_targets.last_mut() {
            frame.saw_opaque = true;
        }
    }

    /// Impl records of generic traits (`impl Convert<f64> for i32`) providing method `name` for
    /// the type registered under `key`: (trait, trait arguments, signature).
    fn trait_candidates(&self, key: &str, name: &str) -> Vec<(String, Vec<Ty>, FnSig)> {
        self.impls_by_type
            .get(key)
            .map(|v| {
                v.iter()
                    .filter(|r| !r.trait_args.is_empty())
                    .filter_map(|r| Some((r.trait_name.clone()?, r.trait_args.clone(), r.methods.get(name)?.clone())))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn has_inherent(&self, key: &str, name: &str) -> bool {
        self.impls_by_type
            .get(key)
            .map(|v| v.iter().any(|r| r.trait_name.is_none() && r.methods.contains_key(name)))
            .unwrap_or(false)
    }

    /// Picks the impl of a generic trait a call refers to: by argument types, then by the
    /// expected result type; zero or several remaining matches are errors (Doc 5 rule 6).
    #[allow(clippy::too_many_arguments)]
    fn choose_trait_impl(&mut self, call_addr: usize, ty_name: &str, name: &str, cands: Vec<(String, Vec<Ty>, FnSig)>, args: &[Arg], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let ats: Vec<Ty> = args.iter().map(|a| self.check_expr(&a.value, None, env, ctx)).collect();
        let fits = |a: &Arg, at: &Ty, p: &Ty| -> bool {
            at == p
                || matches!(at, Ty::Infer(_))
                || matches!(p, Ty::TypeParam(_))
                || (matches!(a.value, Expr::Literal(Literal::Int(_))) && matches!(p, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Usize))
                || (matches!(a.value, Expr::Literal(Literal::Float(_))) && matches!(p, Ty::F32 | Ty::F64))
        };
        let mut viable: Vec<usize> = (0..cands.len())
            .filter(|&i| cands[i].2.params.len() == args.len() && args.iter().zip(ats.iter()).zip(cands[i].2.params.iter()).all(|((a, at), p)| fits(a, at, p)))
            .collect();
        if viable.len() > 1 {
            if let Some(exp) = expected.map(|e| self.zonk(e)) {
                let by_ret: Vec<usize> = viable.iter().copied().filter(|&i| cands[i].2.ret == exp).collect();
                if !by_ret.is_empty() {
                    viable = by_ret;
                }
            }
        }
        let list = |idx: &[usize]| idx.iter().map(|&i| trait_label(&cands[i].0, &cands[i].1)).collect::<Vec<_>>().join(", ");
        match viable.len() {
            1 => {
                let (tn, targs, sig) = cands[viable[0]].clone();
                // integer / float literal arguments take the parameter's type
                for (a, p) in args.iter().zip(sig.params.iter()) {
                    if matches!(a.value, Expr::Literal(_)) {
                        self.check_expr(&a.value, Some(p), env, ctx);
                    }
                }
                self.impl_choice.insert(call_addr, trait_label(&tn, &targs));
                sig.ret
            }
            0 => {
                self.errors.push(TypeError {
                    message: format!(
                        "no implementation of `{}` for `{}` provides `{}` for these arguments (available: {}) (Document 7 §4)",
                        cands[0].0, ty_name, name, list(&(0..cands.len()).collect::<Vec<_>>())
                    ),
                    context: ctx.into(),
                });
                expected.cloned().unwrap_or(Ty::Unit)
            }
            _ => {
                self.errors.push(TypeError {
                    message: format!(
                        "ambiguous call to `{}` on `{}`: it implements {} -- add a type annotation to say which (Document 5 rule 6)",
                        name, ty_name, list(&viable)
                    ),
                    context: ctx.into(),
                });
                expected.cloned().unwrap_or(Ty::Unit)
            }
        }
    }

    /// `x.into()` (Document 11 §2): sugar for `Target::from(x)`, with the target taken from the
    /// expected type. `None` = this is not an `.into()` conversion after all.
    fn check_into(&mut self, call_addr: usize, recv_ty: &Ty, expected: Option<&Ty>, ctx: &str) -> Option<Ty> {
        // inside a generic body a value bounded by `Into<..>` converts to whatever is expected
        if let Ty::Named(n) = recv_ty {
            if self.cur_tparams.contains(n) {
                if !self.cur_bounds.iter().any(|(p, bs)| p == n && bs.iter().any(|b| b == "Into")) {
                    return None;
                }
                return Some(expected.cloned().unwrap_or(Ty::Unit));
            }
        }
        if self.has_method_named(recv_ty, "into") {
            return None;
        }
        let target = match expected.map(|e| self.zonk(e)) {
            Some(t) if !ty_has_infer(&t) && !matches!(t, Ty::Unit) => t,
            _ => {
                self.errors.push(TypeError {
                    message: "cannot infer the target type of `.into()`: annotate the binding or pass it where the type is known (Document 5 rule 6)".into(),
                    context: ctx.into(),
                });
                return Some(Ty::Unit);
            }
        };
        if *recv_ty == target {
            self.into_calls.insert(call_addr, None);
            return Some(target);
        }
        if !self.from_impl_exists(recv_ty, &target) {
            self.errors.push(TypeError {
                message: format!("`.into()` cannot convert `{}` into `{}`: no `impl From<{}> for {}` exists (Document 11 §2)", recv_ty, target, recv_ty, target),
                context: ctx.into(),
            });
            return Some(target);
        }
        self.into_calls.insert(call_addr, Some(target.to_string()));
        Some(target)
    }

    fn has_method_named(&self, ty: &Ty, name: &str) -> bool {
        self.resolve_method(ty, name).is_some()
    }

    /// Does `impl From<src> for target` exist (Document 3 Category F;
    /// Document 11 §2)? Identical types always convert (the blanket
    /// `From<T> for T`), handled by the caller.
    fn from_impl_exists(&self, src: &Ty, target: &Ty) -> bool {
        let Some(key) = ty_lookup_name(target) else { return false };
        self.impls_by_type
            .get(&key)
            .map(|impls| {
                impls.iter().any(|r| {
                    r.trait_name.as_deref() == Some("From") && r.trait_args.first() == Some(src)
                })
            })
            .unwrap_or(false)
    }

    /// Document 11 §2: `expr?`. On `Result<T, E2>` it evaluates to `T`
    /// and routes `E2` to the innermost propagation target; on
    /// `Option<T>` it evaluates to `T` and routes `None`.
    fn check_propagate(&mut self, inner: &Expr, expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let saved = std::mem::replace(&mut self.saw_unresolved, false);
        let operand_ty = self.check_expr(inner, None, env, ctx);
        let operand_unresolved = self.saw_unresolved;
        self.saw_unresolved = saved || operand_unresolved;
        if self.cur_gen.is_some() && matches!(self.top_target(), Some(TargetView::Fn(_))) {
            // Doc 9 §4 / §8.5 say general bodies support `?` but not what it does when the
            // function returns `Generator<T>`: reported, not guessed (PROGRESS.md Phase 12 M2).
            self.errors.push(TypeError {
                message: "`?` cannot be used inside a generator (its result is a `Generator`); yield the error instead: `match r { Ok(v) => yield Ok(v), Err(e) => { yield Err(e); return; } }`".into(),
                context: ctx.into(),
            });
            return match operand_ty {
                Ty::ResultTy(ok, _) => *ok,
                Ty::OptionTy(some) => *some,
                _ => expected.cloned().unwrap_or(Ty::Unit),
            };
        }
        match operand_ty {
            Ty::ResultTy(ok, err) => {
                self.route_result_error(&err, ctx);
                *ok
            }
            Ty::OptionTy(some) => {
                self.route_option_none(ctx);
                *some
            }
            other => {
                if operand_unresolved {
                    // Can't tell what the operand is (stdlib call not yet
                    // modeled) -- stay silent, but remember it so a
                    // `try` block doesn't wrongly conclude "no errors".
                    self.mark_try_opaque();
                } else {
                    self.errors.push(TypeError {
                        message: format!(
                            "the `?` operator can only be applied to `Result<_, _>` or `Option<_>`, found `{}` (Document 11 §2)",
                            other
                        ),
                        context: ctx.into(),
                    });
                }
                expected.cloned().unwrap_or(Ty::Unit)
            }
        }
    }

    /// Returns `Some(converted)` if `src` can flow into `target` (equal
    /// types, or a real `impl From<src> for target`); `None` after
    /// reporting an error otherwise. Document 11 §2: the conversion is
    /// "never automatic/implicit type coercion ... always backed by a
    /// real, developer-written trait implementation".
    fn check_err_conversion(&mut self, src: &Ty, target: &Ty, ctx: &str) -> Option<bool> {
        if src == target {
            return Some(false);
        }
        if self.from_impl_exists(src, target) {
            return Some(true);
        }
        self.errors.push(TypeError {
            message: format!(
                "`?` cannot convert error type `{}` into `{}`: no `impl From<{}> for {}` exists (Document 11 §2)",
                src, target, src, target
            ),
            context: ctx.into(),
        });
        None
    }

    /// Routes the `Err(E2)` half of `?` to the innermost target. The
    /// SAME function serves `?` in a `fn` body and `?` in a `try` block
    /// -- see the `PropTarget` doc comment for why that matters.
    fn route_result_error(&mut self, err: &Ty, ctx: &str) {
        match self.top_target() {
            Some(TargetView::Fn(ret)) => match ret {
                Ty::ResultTy(_, target_err) => {
                    if let Some(converted) = self.check_err_conversion(err, &target_err, ctx) {
                        self.propagations.push(PropagationRecord {
                            kind: PropKind::ResultErr,
                            source: Some(err.clone()),
                            target: Some(*target_err),
                            converted,
                        });
                    }
                }
                other => {
                    self.errors.push(TypeError {
                        message: format!(
                            "`?` on a `Result` requires the enclosing function to return `Result<_, E>`, but it returns `{}` (Document 11 §2)",
                            other
                        ),
                        context: ctx.into(),
                    });
                }
            },
            Some(TargetView::Try) => {
                self.record_try_source(err.clone());
            }
            Some(TargetView::Opaque) => self.closure_needs_ret_type("?", ctx),
            None => {
                self.errors.push(TypeError {
                    message: "`?` used outside any function body".into(),
                    context: ctx.into(),
                });
            }
        }
    }

    fn closure_needs_ret_type(&mut self, what: &str, ctx: &str) {
        self.errors.push(TypeError {
            message: format!("`{}` inside a closure needs the closure's return type: annotate it (`|x| -> Result<T, E> {{ .. }}`) or use the closure where a `fn(..) -> Result<T, E>` type is expected (Document 10 §9.5)", what),
            context: ctx.into(),
        });
    }

    /// Routes the `None` half of `?` on an `Option`.
    fn route_option_none(&mut self, ctx: &str) {
        match self.top_target() {
            Some(TargetView::Fn(ret)) => {
                if matches!(ret, Ty::OptionTy(_)) {
                    self.propagations.push(PropagationRecord {
                        kind: PropKind::OptionNone,
                        source: None,
                        target: None,
                        converted: false,
                    });
                } else {
                    self.errors.push(TypeError {
                        message: format!(
                            "`?` on an `Option` requires the enclosing function to return `Option<_>`, but it returns `{}` (Document 11 §2)",
                            ret
                        ),
                        context: ctx.into(),
                    });
                }
            }
            Some(TargetView::Try) => {
                self.errors.push(TypeError {
                    message: "`?` on an `Option` inside a `try` block is not supported: the block's implicit wrapper returns `Result`, which cannot carry `None` (Document 11 §3; see PROGRESS.md Phase 9 flagged interpretation 3)".into(),
                    context: ctx.into(),
                });
            }
            Some(TargetView::Opaque) => self.closure_needs_ret_type("?", ctx),
            None => {
                self.errors.push(TypeError {
                    message: "`?` used outside any function body".into(),
                    context: ctx.into(),
                });
            }
        }
    }

    /// Picks the single error type a `try` block's implicit wrapper
    /// returns (Document 11 §3's `Result<(), ConfigError>`): the first
    /// source type that EVERY source type equals or converts into via a
    /// real `From` impl. Also emits one `PropagationRecord` per source.
    /// FLAGGED INTERPRETATION: Document 11 §3's example wrapper names a
    /// single declared error type without saying how it is derived when
    /// the block's `?`s carry different types; this is the rule that
    /// reproduces its example (`IoError` + `ConfigError` ->
    /// `ConfigError`, given `From<IoError> for ConfigError`).
    fn resolve_try_error_type(&mut self, sources: &[Ty], ctx: &str) -> Option<Ty> {
        if sources.is_empty() {
            return None;
        }
        let mut chosen: Option<Ty> = None;
        for cand in sources {
            if sources.iter().all(|s| s == cand || self.from_impl_exists(s, cand)) {
                chosen = Some(cand.clone());
                break;
            }
        }
        match chosen {
            Some(target) => {
                for s in sources {
                    self.propagations.push(PropagationRecord {
                        kind: PropKind::ResultErr,
                        source: Some(s.clone()),
                        target: Some(target.clone()),
                        converted: *s != target,
                    });
                }
                Some(target)
            }
            None => {
                let listed: Vec<String> = sources.iter().map(|t| format!("`{}`", t)).collect();
                self.errors.push(TypeError {
                    message: format!(
                        "`try` block propagates error types {} but none of them is a type all the others convert into via `impl From<..>` (Document 11 §3, §2)",
                        listed.join(", ")
                    ),
                    context: ctx.into(),
                });
                Some(sources[0].clone())
            }
        }
    }

    /// Document 11 §3: `try { .. } catch (e) { .. }`.
    fn check_try_catch(
        &mut self,
        key: usize,
        try_block: &Block,
        catch_var: &str,
        catch_block: &Block,
        expected: Option<&Ty>,
        env: &mut Env,
        ctx: &str,
    ) -> Ty {
        self.prop_targets.push(PropTarget::Try(TryFrame { err_sources: Vec::new(), saw_opaque: false }));
        let try_raw = self.check_block(try_block, env, expected, ctx);
        let frame = match self.prop_targets.pop() {
            Some(PropTarget::Try(f)) => f,
            _ => TryFrame { err_sources: Vec::new(), saw_opaque: false },
        };
        let try_ty = try_raw.unwrap_or(Ty::Unit);

        let bound = match self.resolve_try_error_type(&frame.err_sources, ctx) {
            Some(t) => t,
            None => {
                if !frame.saw_opaque {
                    self.errors.push(TypeError {
                        message: "cannot infer the error type of this `try` block: it contains no `?` on a `Result` and no `throw` (Document 5 rule 6: ambiguity is an error, not a default)".into(),
                        context: ctx.into(),
                    });
                }
                Ty::Unit
            }
        };

        // Phase 10: record the wrapper's `Result<value, error>` shape for
        // the desugar pass (a block that cannot fall through carries `()`).
        self.try_info.insert(key, (if try_ty == Ty::Never { Ty::Unit } else { try_ty.clone() }, bound.clone()));

        env.push();
        env.insert(catch_var.to_string(), bound);
        let catch_expected: Option<Ty> = if try_ty == Ty::Never { expected.cloned() } else { Some(try_ty.clone()) };
        let catch_ty = self.check_block(catch_block, env, catch_expected.as_ref(), ctx).unwrap_or(Ty::Unit);
        env.pop();

        if try_ty == Ty::Never {
            catch_ty
        } else if catch_ty == Ty::Never {
            try_ty
        } else {
            if catch_ty != try_ty {
                self.errors.push(TypeError {
                    message: format!(
                        "`try` block and `catch` block have incompatible types: `{}` and `{}` (Document 5 rule 5: no cross-branch guessing)",
                        try_ty, catch_ty
                    ),
                    context: ctx.into(),
                });
            }
            try_ty
        }
    }

    /// `return` / `return <expr>` (Document 11 §4). The value is checked
    /// against the enclosing function's declared return type.
    /// Bare `return;` is NOT validated against a non-unit return type
    /// (generators/async make that rule non-trivial) -- known gap.
    /// `yield v;` (Doc 9 §4): only inside a generator function, and `v` must have the
    /// generator's item type.
    fn check_yield(&mut self, value: &Expr, env: &mut Env, ctx: &str) {
        match self.cur_gen.clone() {
            Some(item) if !matches!(self.top_target(), Some(TargetView::Try)) => {
                let before = self.errors.len();
                let t = self.check_expr(value, Some(&item), env, ctx);
                if self.errors.len() > before {
                    // the operand reported its own mismatch: say that it is the `yield` that failed
                    let m = &mut self.errors[before].message;
                    *m = format!("`yield` in a generator that yields `{}` (`-> Generator<{}>`): {}", item, item, m);
                } else if t != item && t != Ty::Never && !(ty_has_infer(&t) || ty_has_infer(&item)) {
                    self.errors.push(TypeError {
                        message: format!("`yield` of a `{}` value in a generator that yields `{}` (`-> Generator<{}>`)", t, item, item),
                        context: ctx.into(),
                    });
                } else if ty_has_infer(&t) || ty_has_infer(&item) {
                    self.unify_ty(&t, &item);
                }
            }
            Some(_) => {
                self.check_expr(value, None, env, ctx);
                self.errors.push(TypeError {
                    message: "`yield` inside a `try` block is not supported: the block is lowered to a separate function (Document 11 §3); move the `yield` out of the `try`".into(),
                    context: ctx.into(),
                });
            }
            None if self.cur_async_fn.is_some() => {
                self.check_expr(value, None, env, ctx);
                self.errors.push(TypeError {
                    message: "`yield` inside an `async fn`: an async function produces one value (its result); only a generator function (`-> Generator<T>`) can `yield` (Document 9 §4, Document 12 §11.4)".into(),
                    context: ctx.into(),
                });
            }
            None => {
                self.check_expr(value, None, env, ctx);
                self.errors.push(TypeError {
                    message: "`yield` outside a generator function: only a function declared `fn name(..) -> Generator<T>` can `yield` (a closure cannot be a generator) (Document 9 §4)".into(),
                    context: ctx.into(),
                });
            }
        }
    }

    fn check_return(&mut self, value: Option<&Expr>, env: &mut Env, ctx: &str) {
        if self.cur_gen.is_some() && matches!(self.top_target(), Some(TargetView::Fn(_))) {
            // a generator's items are its `yield`s; `return;` just ends it
            if let Some(e) = value {
                self.check_expr(e, None, env, ctx);
                self.errors.push(TypeError {
                    message: "`return` with a value inside a generator: its items are produced with `yield`; use `return;` to end the generator early (Document 9 §4)".into(),
                    context: ctx.into(),
                });
            }
            return;
        }
        let expected: Option<Ty> = match self.top_target() {
            Some(TargetView::Fn(t)) => Some(t),
            Some(TargetView::Try) => {
                self.errors.push(TypeError {
                    message: "`return` directly inside a `try` block is ambiguous: under Document 11 §3's wrapper-function desugaring it would return from the wrapper, not the enclosing function; move the `return` into the `catch` block or after the `try` (see PROGRESS.md Phase 9 flagged interpretation 2)".into(),
                    context: ctx.into(),
                });
                None
            }
            Some(TargetView::Opaque) | None => None,
        };
        let opaque = matches!(self.top_target(), Some(TargetView::Opaque));
        let vt = match value {
            Some(e) => Some(self.check_expr(e, expected.as_ref(), env, ctx)),
            None => Some(Ty::Unit),
        };
        if opaque {
            if let (Some(slot), Some(t)) = (self.closure_ret_seen.last_mut(), vt) {
                if slot.is_none() {
                    *slot = Some(t);
                }
            }
        }
    }

    /// `Ok(x)` / `Err(e)` / `Some(x)` / `None` (Document 11 §1, built on
    /// `builtin_variants`'s single table).
    ///
    /// `Some(x)` alone determines its full type (`Option<typeof x>`).
    /// `Ok(x)`, `Err(e)` and `None` do NOT -- each leaves one type
    /// parameter free -- so without an expected type they are ambiguous
    /// and, per Document 5 inference rule 6, an error asking for an
    /// annotation (never a silent default). Inside a closure body,
    /// where return types aren't tracked yet, they stay silent instead.
    fn check_variant_ctor(&mut self, name: &str, args: &[Arg], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let arity = if name == "None" { 0 } else { 1 };
        if args.len() != arity {
            self.errors.push(TypeError {
                message: format!("`{}` expects {} argument(s), found {} (Document 11 §1)", name, arity, args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
            return expected.cloned().unwrap_or(Ty::Unit);
        }
        let (payload_expected, whole): (Option<Ty>, Option<Ty>) = match (name, expected) {
            ("Ok", Some(Ty::ResultTy(ok, _))) => (Some((**ok).clone()), expected.cloned()),
            ("Err", Some(Ty::ResultTy(_, err))) => (Some((**err).clone()), expected.cloned()),
            ("Some", Some(Ty::OptionTy(inner))) => (Some((**inner).clone()), expected.cloned()),
            ("None", Some(Ty::OptionTy(_))) => (None, expected.cloned()),
            _ => (None, None),
        };
        let payload_ty: Option<Ty> = if arity == 1 {
            Some(self.check_expr(&args[0].value, payload_expected.as_ref(), env, ctx))
        } else {
            None
        };
        if let Some(w) = whole {
            return w;
        }
        let family = if name == "Ok" || name == "Err" { "Result" } else { "Option" };
        if let Some(exp) = expected {
            self.errors.push(TypeError {
                message: format!("`{}` builds a `{}` value, but `{}` is expected", name, family, exp),
                context: ctx.into(),
            });
            return exp.clone();
        }
        if name == "Some" {
            return Ty::OptionTy(Box::new(payload_ty.unwrap_or(Ty::Unit)));
        }
        if !self.top_is_opaque() {
            self.errors.push(TypeError {
                message: format!(
                    "cannot infer the full type of `{}`: it leaves a type parameter of `{}` undetermined -- add a type annotation (Document 5 rule 6)",
                    name, family
                ),
                context: ctx.into(),
            });
        }
        Ty::Unit
    }

    /// `panic(msg)`, `assert(cond)`, `ensure(cond, err)` (Document 11
    /// §4, §5). Type-level behavior only; debug-vs-release stripping of
    /// `assert` is a codegen concern (Phase 10) with nothing to strip
    /// yet -- see PROGRESS.md.
    fn check_error_intrinsic(&mut self, name: &str, args: &[Arg], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        let (want, result): (usize, Ty) = match name {
            "panic" => (1, Ty::Never),
            "assert" => (1, Ty::Unit),
            _ => (2, Ty::Unit), // `ensure`, result rebuilt below
        };
        if args.len() != want {
            self.errors.push(TypeError {
                message: format!("`{}` expects {} argument(s), found {} (Document 11 §4/§5)", name, want, args.len()),
                context: ctx.into(),
            });
            for a in args {
                self.check_expr(&a.value, None, env, ctx);
            }
            return if name == "panic" { Ty::Never } else { expected.cloned().unwrap_or(Ty::Unit) };
        }
        match name {
            "panic" => {
                self.check_expr(&args[0].value, Some(&Ty::StringTy), env, ctx);
                result
            }
            "assert" => {
                self.check_expr(&args[0].value, Some(&Ty::Bool), env, ctx);
                result
            }
            _ => {
                self.check_expr(&args[0].value, Some(&Ty::Bool), env, ctx);
                let err_expected = match expected {
                    Some(Ty::ResultTy(_, e)) => Some((**e).clone()),
                    _ => None,
                };
                let err_ty = self.check_expr(&args[1].value, err_expected.as_ref(), env, ctx);
                Ty::ResultTy(Box::new(Ty::Unit), Box::new(err_ty))
            }
        }
    }

    /// The field types a constructor named `name` (last path segment)
    /// carries when matched against a value of type `ty`, if known:
    /// built-in `Option`/`Result` variants, user enum variants, or a
    /// tuple struct's single constructor.
    fn ctor_field_types(&self, name: &str, ty: &Ty) -> Option<Vec<Ty>> {
        if let Some(variants) = builtin_variants(ty) {
            return variants.into_iter().find(|(n, _)| *n == name).map(|(_, tys)| tys);
        }
        if let Ty::Generic(tn, targs) = ty {
            if let Some(shape) = self.enums.get(tn) {
                let subst: HashMap<String, Ty> = generic_subst(&shape.generics, targs);
                return shape.variants.iter().find(|(n, _)| n.as_str() == name).map(|(_, tys)| tys.iter().map(|t| substitute_type_params(t, &subst)).collect());
            }
        }
        if let Ty::Named(tn) = ty {
            if let Some(shape) = self.enums.get(tn) {
                return shape.variants.iter().find(|(n, _)| n.as_str() == name).map(|(_, tys)| tys.clone());
            }
            if let Some(shape) = self.structs.get(tn) {
                if shape.is_tuple && tn.as_str() == name {
                    return Some(shape.fields.iter().map(|(_, t)| t.clone()).collect());
                }
            }
        }
        None
    }

    /// Binds the variables a match-arm pattern introduces, with types
    /// taken from the scrutinee's shape. When a constructor's field
    /// types can't be determined (scrutinee is an unresolved stdlib
    /// value), sub-pattern variables are bound as `()` -- this
    /// checker's existing "unknown => `()`" convention -- instead of
    /// being left undefined, which would report a false "undefined
    /// variable" for perfectly valid code.
    /// Phase 11c C3: a struct/enum that contains itself BY VALUE has infinite size (it needs a
    /// `Box`, Document 6/13), and a `@copy` type cannot own heap memory (Document 3 category C).
    fn check_type_layouts(&mut self) {
        let mut names: Vec<String> = self.structs.keys().cloned().chain(self.enums.keys().cloned()).collect();
        names.sort();
        names.dedup();
        for start in names {
            let mut seen = std::collections::HashSet::new();
            if self.contains_by_value(&start, &start, &mut seen) {
                self.errors.push(TypeError {
                    message: format!("recursive type `{}` has infinite size: a value of `{}` contains another `{}` directly; put the recursive field behind a `Box<{}>` (Document 6 / Document 13 §2)", start, start, start, start),
                    context: start.clone(),
                });
            }
        }
        let mut copies: Vec<String> = self.copy_structs.iter().cloned().collect();
        copies.sort();
        for c in copies {
            let bad = self.structs.get(&c).and_then(|sh| sh.fields.iter().find(|(_, t)| self.owns_heap(t, 0)).cloned());
            if let Some((f, t)) = bad {
                self.errors.push(TypeError {
                    message: format!("`@copy` struct `{}` cannot own heap memory: field `{}` has type `{}` (a copy type is duplicated bit for bit, which would free it twice; Document 3 category C / Document 13)", c, f, t),
                    context: c.clone(),
                });
            }
        }
    }

    /// Does `cur` (a struct/enum name) contain a value of `target` by value, directly or through
    /// other by-value fields (not through `Box`/`Rc`/references/`[T]`/`String`)?
    fn contains_by_value(&self, cur: &str, target: &str, seen: &mut std::collections::HashSet<String>) -> bool {
        if !seen.insert(cur.to_string()) {
            return false;
        }
        let mut tys: Vec<Ty> = Vec::new();
        if let Some(sh) = self.structs.get(cur) {
            tys.extend(sh.fields.iter().map(|(_, t)| t.clone()));
        }
        if let Some(sh) = self.enums.get(cur) {
            for (_, fs) in &sh.variants {
                tys.extend(fs.iter().cloned());
            }
        }
        fn walk(me: &TypeChecker, t: &Ty, target: &str, seen: &mut std::collections::HashSet<String>) -> bool {
            match t {
                Ty::Named(n) | Ty::Generic(n, _) if !is_heap_generic(n) => {
                    n == target || me.contains_by_value(n, target, seen)
                }
                Ty::Tuple(ts) => ts.iter().any(|x| walk(me, x, target, seen)),
                Ty::Fixed(x, _) | Ty::SymFixed(x, _) | Ty::OptionTy(x) => walk(me, x, target, seen),
                Ty::ResultTy(a, b) => walk(me, a, target, seen) || walk(me, b, target, seen),
                _ => false,
            }
        }
        tys.iter().any(|t| walk(self, t, target, seen))
    }

    /// Addresses of the expressions whose type owns heap memory (for the borrow checker's move tracking).
    pub fn owning_expr_addrs(&self) -> std::collections::HashSet<usize> {
        self.expr_types
            .iter()
            .filter(|(a, t)| {
                if !self.owns_heap(t, 0) {
                    return false;
                }
                // Phase 12 M1: a function VALUE that is a plain name (a function item or a local
                // binding) or a closure literal does not by itself own anything new; whether a
                // closure owns its environment is decided by `borrow.rs` (capture modes).
                if matches!(t, Ty::Fn(..)) {
                    // SAFETY: addresses in `expr_types` are the AST nodes of the checked program.
                    let e: &Expr = unsafe { &*(**a as *const Expr) };
                    return !matches!(e, Expr::Ident(_) | Expr::Closure(_) | Expr::Path(_));
                }
                true
            })
            .map(|(a, _)| *a)
            .collect()
    }

    /// Names of the declared functions.
    pub fn function_names(&self) -> std::collections::HashSet<String> {
        self.functions.keys().cloned().collect()
    }

    /// Calls that return a lock guard (Phase 13 M2).
    pub fn guard_expr_addrs(&self) -> std::collections::HashSet<usize> {
        self.guard_exprs.clone()
    }

    /// For every expression of tuple type: which elements are `Copy`. The borrow pass uses it to move-track the
    /// names a destructuring `let (a, b) = ..` binds (Phase 13 M3).
    pub fn tuple_copy_map(&self) -> HashMap<usize, Vec<bool>> {
        self.expr_types
            .iter()
            .filter_map(|(k, t)| match t {
                Ty::Tuple(ts) => Some((*k, ts.iter().map(|x| self.is_copy_ty(x)).collect())),
                _ => None,
            })
            .chain(self.select_copy.iter().map(|(k, c)| (*k, vec![*c])))
            .collect()
    }

    /// Receiver expressions of `JoinHandle::join` calls (Phase 12 M3).
    pub fn join_receiver_addrs(&self) -> std::collections::HashSet<usize> {
        self.join_receivers.clone()
    }

    /// Addresses of expressions whose type is a function type (Phase 12 M1).
    pub fn fn_expr_addrs(&self) -> std::collections::HashSet<usize> {
        self.expr_types.iter().filter(|(_, t)| matches!(t, Ty::Fn(..))).map(|(a, _)| *a).collect()
    }

    /// Does `name` (a struct or enum, or the base name of a generic one) implement the compiler-known
    /// `Drop` trait (Document 6 §9.9)?
    /// Field types of struct `name`, in declaration order.
    pub fn struct_field_types(&self, name: &str) -> Option<Vec<Ty>> {
        self.structs.get(name).map(|s| s.fields.iter().map(|(_, t)| t.clone()).collect())
    }

    /// Payload types of the variant `variant` (last path segment) of enum `name`.
    pub fn enum_variant_types(&self, name: &str, variant: &str) -> Option<Vec<Ty>> {
        let v = variant.rsplit("::").next().unwrap_or(variant);
        self.enums.get(name)?.variants.iter().find(|(n, _)| n == v).map(|(_, t)| t.clone())
    }

    pub fn has_drop_impl_named(&self, name: &str) -> bool {
        self.impls_by_type.get(name).map_or(false, |v| v.iter().any(|r| r.trait_name.as_deref() == Some("Drop")))
            || self.generic_impls.get(name).map_or(false, |v| v.iter().any(|g| g.trait_name.as_deref() == Some("Drop")))
    }

    /// Does a value of `t` own heap memory (so that binding it by value would be a move)?
    pub fn owns_heap(&self, t: &Ty, depth: u32) -> bool {
        if depth > 32 {
            return true;
        }
        match t {
            Ty::StringTy | Ty::Array(_) | Ty::Fn(..) => true,
            // `ActorRef<A>` is a plain, copyable pointer: actors live until the process exits (M5)
            Ty::Generic(n, _) if n == "ActorRef" => false,
            // an `Atomic<T>` is not duplicable (it has one address): it is move-tracked, but owns no heap memory
            Ty::Generic(n, _) if n == "Atomic" => true,
            // locks and guards are never copied: move-tracked (a lock has one address; a guard one release)
            Ty::Generic(n, _) if crate::locks::is_lock_generic(n) || crate::locks::is_guard_generic(n) => true,
            // a channel handle is one counted reference: move-tracked, dropped once (Document 12 §11.13)
            Ty::Generic(n, _) if crate::channels::is_chan_generic(n) && !self.structs.contains_key(n.as_str()) => true,
            Ty::Named(n) if (n == "Spinlock" || n == "SpinlockGuard") && !self.structs.contains_key(n.as_str()) => true,
            Ty::Generic(n, _) if is_heap_generic(n) => true,
            // a generic struct/enum with a `Drop` impl is move-tracked before monomorphization too
            Ty::Generic(n, _) if self.has_drop_impl_named(n) => true,
            Ty::Tuple(ts) => ts.iter().any(|x| self.owns_heap(x, depth + 1)),
            Ty::Fixed(x, _) => self.owns_heap(x, depth + 1),
            Ty::OptionTy(x) => self.owns_heap(x, depth + 1),
            Ty::ResultTy(a, b) => self.owns_heap(a, depth + 1) || self.owns_heap(b, depth + 1),
            // a type with a `Drop` impl owns a resource, so it is always move-tracked (Document 6 §9.9)
            Ty::Named(n) if self.has_drop_impl_named(n) => true,
            Ty::Named(n) => {
                if let Some(sh) = self.structs.get(n) {
                    sh.fields.iter().any(|(_, f)| self.owns_heap(f, depth + 1))
                } else if let Some(sh) = self.enums.get(n) {
                    sh.variants.iter().any(|(_, fs)| fs.iter().any(|f| self.owns_heap(f, depth + 1)))
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Does the place `e` go THROUGH an `Rc`/`Arc` (a field, element or `*` of one)? Such a place is
    /// shared, so it cannot be written or mutably borrowed.
    pub fn expr_through_shared(&self, e: &Expr) -> bool {
        let shared = |x: &Expr| matches!(self.expr_types.get(&(x as *const Expr as usize)), Some(Ty::Generic(n, _)) if n == "Rc" || n == "Arc")
            || matches!(self.expr_types.get(&(x as *const Expr as usize)), Some(Ty::Ref(_, i)) if matches!(&**i, Ty::Generic(n, _) if n == "Rc" || n == "Arc"));
        match e {
            Expr::Paren(i) => self.expr_through_shared(i),
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => shared(expr) || self.expr_through_shared(expr),
            Expr::Deref(inner) => shared(inner) || self.expr_through_shared(inner),
            _ => false,
        }
    }

    /// Does the place `e` go through the guard of `RwLock::read` (shared access only, Document 14 §9.5)?
    pub fn expr_through_read_guard(&self, e: &Expr) -> bool {
        let rg = |x: &Expr| match self.expr_types.get(&(x as *const Expr as usize)) {
            Some(t) => crate::locks::is_read_guard(t) || matches!(t, Ty::Ref(_, i) if crate::locks::is_read_guard(i)),
            None => false,
        };
        match e {
            Expr::Paren(i) => self.expr_through_read_guard(i),
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => rg(expr) || self.expr_through_read_guard(expr),
            Expr::Deref(inner) => rg(inner) || self.expr_through_read_guard(inner),
            _ => false,
        }
    }

    /// Is the place expression `e` reached through a reference (so it is borrowed, not owned)?
    fn expr_behind_ref(&self, e: &Expr) -> bool {
        // behind a reference, or inside a shared `Rc`/`Arc` (whose content is never moved out)
        let is_ref = |x: &Expr| match self.expr_types.get(&(x as *const Expr as usize)) {
            Some(Ty::Ref(..)) => true,
            Some(Ty::Generic(n, _)) => n == "Rc" || n == "Arc" || crate::locks::is_guard_generic(n),
            _ => false,
        };
        match e {
            Expr::Paren(i) => self.expr_behind_ref(i),
            Expr::Ident(n) => (n == "self" && self.self_borrowed) || is_ref(e),
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => is_ref(expr) || self.expr_behind_ref(expr),
            Expr::Deref(inner) => match self.expr_types.get(&(inner.as_ref() as *const Expr as usize)) {
                Some(Ty::Generic(n, _)) if n == "Box" => self.expr_behind_ref(inner),
                _ => true,
            },
            _ => false,
        }
    }

    fn bind_pattern(&self, pat: &Pattern, ty: &Ty, env: &mut Env, by_ref: bool) {
        match pat {
            Pattern::Wildcard | Pattern::Literal(_) | Pattern::Array(..) => {}
            Pattern::Mut(n) => {
                let bt = if by_ref && self.owns_heap(ty, 0) { Ty::Ref(false, Box::new(ty.clone())) } else { ty.clone() };
                env.insert(n.clone(), bt);
                env.mark_mut(n);
            }
            Pattern::Ident(n) => {
                // A path (`HttpMethod::Get`) or a nullary variant of the
                // scrutinee's own type (`None`) is a constructor test,
                // not a fresh binding -- same rule `exhaustive.rs` uses.
                let is_ctor = n.contains("::") || {
                    let last = n.rsplit("::").next().unwrap_or(n.as_str());
                    self.ctor_field_types(last, ty).map(|f| f.is_empty()).unwrap_or(false)
                };
                if !is_ctor {
                    // behind a reference a binding that owns heap memory is a reference to it
                    let bt = if by_ref && self.owns_heap(ty, 0) { Ty::Ref(false, Box::new(ty.clone())) } else { ty.clone() };
                    env.insert(n.clone(), bt);
                }
            }
            Pattern::Tuple(subs) => match ty {
                Ty::Tuple(tys) if tys.len() == subs.len() => {
                    for (p, t) in subs.iter().zip(tys.iter()) {
                        self.bind_pattern(p, t, env, by_ref);
                    }
                }
                _ => {
                    for p in subs {
                        self.bind_pattern(p, &Ty::Unit, env, by_ref);
                    }
                }
            },
            Pattern::TupleStruct(name, subs) => {
                let last = name.rsplit("::").next().unwrap_or(name.as_str());
                match self.ctor_field_types(last, ty) {
                    Some(tys) if tys.len() == subs.len() => {
                        for (p, t) in subs.iter().zip(tys.iter()) {
                            self.bind_pattern(p, t, env, by_ref);
                        }
                    }
                    _ => {
                        for p in subs {
                            self.bind_pattern(p, &Ty::Unit, env, by_ref);
                        }
                    }
                }
            }
            Pattern::Or(alts) => {
                for a in alts {
                    self.bind_pattern(a, ty, env, by_ref);
                }
            }
        }
    }

    pub fn satisfies_bound(&self, ty: &Ty, trait_name: &str) -> bool {
        let Some(key) = ty_lookup_name(ty) else { return false };
        if let Ty::Generic(gn, gargs) = ty {
            if let Some(imps) = self.generic_impls.get(gn) {
                if imps.iter().any(|i| i.trait_name.as_deref() == Some(trait_name) && self.impl_subst(i, gargs).is_some()) {
                    return true;
                }
            }
        }
        self.impls_by_type.get(&key)
            .map(|impls| impls.iter().any(|r| r.trait_name.as_deref() == Some(trait_name)))
            .unwrap_or(false)
    }

    /// `Enum::Variant(args)` for a generic enum: infers the enum's type
    /// arguments from the expected type and the payload values.
    #[allow(clippy::too_many_arguments)]
    fn check_generic_variant(&mut self, callee: &Expr, en: &str, vn: &str, shape: &EnumShape, args: &[Arg], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        if let Some(inst) = self.inst_of(expected, en) {
            // checking an instantiated copy: the instance enum is an ordinary one
            if let Some((_, data)) = self.enums.get(&inst).and_then(|s| s.variants.iter().find(|(n, _)| n == vn).cloned()) {
                for (i, a) in args.iter().enumerate() {
                    self.check_expr(&a.value, data.get(i), env, ctx);
                }
                self.inst_names.insert(callee as *const Expr as usize, inst.clone());
                return Ty::Named(inst);
            }
        }
        let Some((_, data)) = shape.variants.iter().find(|(n, _)| n == vn).cloned() else {
            self.errors.push(TypeError { message: self.no_variant_message(&en, &vn), context: ctx.into() });
            for a in args { self.check_expr(&a.value, None, env, ctx); }
            return Ty::Named(en.to_string());
        };
        let gnames: Vec<String> = shape.generics.iter().map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() }).collect();
        let const_names: Vec<String> = shape.generics.iter().filter_map(|g| if let GenericParam::Const { name, .. } = g { Some(name.clone()) } else { None }).collect();
        let mut subst: HashMap<String, Ty> = HashMap::new();
        if let Some(Ty::Generic(xn, xa)) = expected {
            if xn == en {
                subst = generic_subst(&shape.generics, xa);
            }
        }
        for (i, a) in args.iter().enumerate() {
            let exp_p = data.get(i).map(|p| substitute_type_params(p, &subst)).filter(|p| !format!("{:?}", p).contains("TypeParam"));
            let at = self.check_expr(&a.value, exp_p.as_ref(), env, ctx);
            if let Some(p) = data.get(i) {
                unify_infer(p, &at, &mut subst);
            }
        }
        if args.len() != data.len() {
            self.errors.push(TypeError { message: format!("`{}::{}` expects {} argument(s), found {}", en, vn, data.len(), args.len()), context: ctx.into() });
        }
        for g in &gnames {
            if !subst.contains_key(g) {
                if const_names.contains(g) {
                    self.errors.push(TypeError { message: format!("cannot infer const generic parameter `{}` of `{}::{}`; add a type annotation (Document 5 rule 6)", g, en, vn), context: ctx.into() });
                    subst.insert(g.clone(), Ty::ConstVal(0));
                    continue;
                }
                let v = self.fresh_var(format!("cannot infer type parameter `{}` of `{}::{}`; add a type annotation (Document 5 rule 6)", g, en, vn), ctx);
                subst.insert(g.clone(), v);
            }
        }
        let full = Ty::Generic(en.to_string(), gnames.iter().map(|g| ty_garg(subst[g].clone())).collect());
        if !self.mentions_tparam(&full) {
            self.type_paths.insert(callee as *const Expr as usize, full.clone());
        }
        full
    }

    /// Phase 11c C1: a call of a method that declares its own type parameters
    /// (`fn pick<U>(self, u: U) -> U`): `U` is inferred from the arguments like a
    /// generic function's (Doc 8 §1/§2), bounds are checked, and the concrete
    /// instance is recorded for `mono` (which adds `pick$f64` to the impl).
    #[allow(clippy::too_many_arguments)]
    fn check_generic_method_call(&mut self, call_addr: usize, recv_ty: &Ty, name: &str, sig: FnSig, args: &[Arg], gens: &[Type], env: &mut Env, ctx: &str) -> Ty {
        let mut subst: HashMap<String, Ty> = HashMap::new();
        if gens.len() > sig.own.len() {
            self.errors.push(TypeError { message: format!("method `{}` takes {} type argument(s), but {} were given", name, sig.own.len(), gens.len()), context: ctx.into() });
        }
        for (pn, ta) in sig.own.iter().zip(gens.iter()) {
            subst.insert(pn.clone(), resolve_targ(ta));
        }
        for (i, a) in args.iter().enumerate() {
            let exp = sig.params.get(i).map(|p| substitute_type_params(p, &subst)).filter(|p| !format!("{:?}", p).contains("TypeParam"));
            let at = self.check_expr(&a.value, exp.as_ref(), env, ctx);
            if let Some(p) = sig.params.get(i) {
                unify_infer(p, &at, &mut subst);
            }
        }
        if args.len() != sig.params.len() {
            self.errors.push(TypeError {
                message: format!("method `{}` on `{}` expects {} argument(s), found {}", name, recv_ty, sig.params.len(), args.len()),
                context: ctx.into(),
            });
        }
        for n in &sig.own {
            if !subst.contains_key(n) {
                let v = self.fresh_var(format!("cannot infer type parameter `{}` of method `{}`; add an explicit annotation (Document 5 rule 6)", n, name), ctx);
                subst.insert(n.clone(), v);
            }
        }
        for (pn, tns) in &sig.own_bounds {
            let Some(concrete) = subst.get(pn).map(|c| self.zonk(c)) else { continue };
            if ty_has_infer(&concrete) {
                for tn in tns {
                    self.pending_bounds.push((concrete.clone(), tn.clone(), pn.clone(), name.to_string(), ctx.to_string()));
                }
                continue;
            }
            for tn in tns {
                let ok = match &concrete {
                    Ty::Named(n) if self.cur_tparams.contains(n) => self.cur_bounds.iter().any(|(p, bs)| p == n && bs.contains(tn)),
                    _ => self.satisfies_bound(&concrete, tn),
                };
                if !ok {
                    self.errors.push(TypeError {
                        message: format!("type `{}` does not satisfy bound `{}` required for generic parameter `{}` of method `{}` (Document 8 §2/§3)", concrete, tn, pn, name),
                        context: ctx.into(),
                    });
                }
            }
        }
        let tys: Vec<Ty> = sig.own.iter().map(|n| subst[n].clone()).collect();
        // only a receiver of a concrete, non-generic type is recorded: a generic
        // impl is instantiated first (`Box2<i32>` -> `Box2$i32`) and the call is
        // seen again, on the instance, in the next round
        if let Ty::Named(tn) = recv_ty {
            if !self.cur_tparams.contains(tn) && tys.iter().all(|t| !self.mentions_tparam(t)) {
                self.method_instances.insert(call_addr, (tn.clone(), name.to_string(), tys));
            }
        }
        substitute_type_params(&sig.ret, &subst)
    }

    fn generic_method_sig(&self, gn: &str, gargs: &[GenericArg], name: &str) -> Option<FnSig> {
        for imp in self.generic_impls.get(gn)? {
            if let Some(m) = imp.methods.get(name) {
                let Some(subst) = self.impl_subst(imp, gargs) else { continue };
                return Some(FnSig {
                    params: m.params.iter().map(|p| substitute_type_params(p, &subst)).collect(),
                    ret: substitute_type_params(&m.ret, &subst),
                    has_default_body: true,
                    own: m.own.clone(),
                    own_bounds: m.own_bounds.clone(),
                });
            }
        }
        // a default method of the impl's trait that the impl did not override
        for imp in self.generic_impls.get(gn)? {
            let Some(tn) = &imp.trait_name else { continue };
            let Some(shape) = self.traits.get(tn) else { continue };
            let Some(sig) = shape.methods.get(name) else { continue };
            if !sig.has_default_body {
                continue;
            }
            let Some(mut subst) = self.impl_subst(imp, gargs) else { continue };
            let self_ty = Ty::Generic(gn.to_string(), gargs.to_vec());
            let targs: Vec<Ty> = imp.trait_args.iter().map(|a| substitute_type_params(a, &subst)).collect();
            for (g, a) in shape.generics.iter().zip(targs.iter()) {
                subst.insert(g.clone(), a.clone());
            }
            subst.insert("Self".to_string(), self_ty);
            let fix = |t: &Ty| substitute_type_params(&mark_type_params(t.clone(), &["Self".to_string()]), &subst);
            return Some(FnSig { params: sig.params.iter().map(fix).collect(), ret: fix(&sig.ret), has_default_body: true, own: Vec::new(), own_bounds: Vec::new() });
        }
        None
    }

    /// `Type::f(args)` / `Type::<A>::f(args)` where `Type` has generic impls:
    /// infers the impl's type arguments from turbofish, the expected type and
    /// the arguments (Doc 5 rule 3/4); ambiguity is an error (rule 6).
    #[allow(clippy::too_many_arguments)]
    fn check_generic_assoc_call(&mut self, callee: &Expr, tn: &str, fname: &str, gens: &[(usize, Vec<Type>)], args: &[Arg], expected: Option<&Ty>, env: &mut Env, ctx: &str) -> Ty {
        if let Some(inst) = self.inst_of(expected, tn) {
            if let Some(sig) = self.resolve_method(&Ty::Named(inst.clone()), fname) {
                for (i, a) in args.iter().enumerate() {
                    self.check_expr(&a.value, sig.params.get(i), env, ctx);
                }
                self.inst_names.insert(callee as *const Expr as usize, inst);
                return sig.ret;
            }
        }
        let impls = self.generic_impls.get(tn).cloned().unwrap_or_default();
        let Some((imp, m)) = impls.iter().find_map(|i| i.methods.get(fname).map(|m| (i.clone(), m.clone()))) else {
            self.errors.push(TypeError { message: format!("no associated function `{}` found for generic type `{}`", fname, tn), context: ctx.into() });
            for a in args { self.check_expr(&a.value, None, env, ctx); }
            return Ty::Unit;
        };
        let mut subst: HashMap<String, Ty> = HashMap::new();
        for (seg, targs) in gens {
            if *seg == 0 {
                for (ta, t) in imp.target_args.iter().zip(targs.iter()) {
                    unify_infer(ta, &resolve_targ(t), &mut subst);
                }
            }
        }
        if let Some(exp) = expected {
            unify_infer(&m.ret, exp, &mut subst);
        }
        for (i, a) in args.iter().enumerate() {
            let exp_p = m.params.get(i).map(|p| substitute_type_params(p, &subst)).filter(|p| !format!("{:?}", p).contains("TypeParam"));
            let at = self.check_expr(&a.value, exp_p.as_ref(), env, ctx);
            if let Some(p) = m.params.get(i) {
                unify_infer(p, &at, &mut subst);
            }
        }
        if args.len() != m.params.len() {
            self.errors.push(TypeError { message: format!("`{}::{}` expects {} argument(s), found {}", tn, fname, m.params.len(), args.len()), context: ctx.into() });
        }
        for g in &imp.generics {
            if !subst.contains_key(g) {
                let v = self.fresh_var(format!("cannot infer type parameter `{}` of `{}::{}`; annotate the binding or write `{}::<..>::{}(..)` (Document 5 rule 6)", g, tn, fname, tn, fname), ctx);
                subst.insert(g.clone(), v);
            }
        }
        let ret = substitute_type_params(&m.ret, &subst);
        let targs: Vec<GenericArg> = imp.target_args.iter().map(|t| ty_garg(substitute_type_params(t, &subst))).collect();
        let full = Ty::Generic(tn.to_string(), targs);
        if !self.mentions_tparam(&full) {
            self.type_paths.insert(callee as *const Expr as usize, full);
        }
        ret
    }

    fn resolve_method(&self, recv_ty: &Ty, name: &str) -> Option<FnSig> {
        match recv_ty {
            Ty::DynTrait(trait_name, targs, _) => {
                let shape = self.traits.get(trait_name)?;
                let sig = shape.methods.get(name)?.clone();
                if targs.is_empty() || shape.generics.is_empty() {
                    return Some(sig);
                }
                // `dyn Source<i32>`: the trait's own parameters are fixed by the object type
                let mut names: Vec<String> = shape.generics.clone();
                names.push("Self".to_string());
                let subst: HashMap<String, Ty> = shape.generics.iter().cloned().zip(targs.iter().cloned()).collect();
                let fix = |t: &Ty| substitute_type_params(&mark_type_params(t.clone(), &names), &subst);
                Some(FnSig { params: sig.params.iter().map(fix).collect(), ret: fix(&sig.ret), has_default_body: sig.has_default_body, own: sig.own.clone(), own_bounds: sig.own_bounds.clone() })
            }
            Ty::Generic(gn, gargs) if self.generic_impls.contains_key(gn) => self.generic_method_sig(gn, gargs, name),
            // Phase 11b-2 (Doc 8 §2): inside a generic body a value of type `T`
            // has exactly the methods of the traits `T` is bounded by.
            Ty::Named(n) if self.cur_tparams.contains(n) => {
                let self_subst: HashMap<String, Ty> = std::iter::once(("Self".to_string(), Ty::Named(n.clone()))).collect();
                for (p, bs) in &self.cur_bounds {
                    if p != n {
                        continue;
                    }
                    for b in bs {
                        if let Some(sig) = self.traits.get(b).and_then(|s| s.methods.get(name)) {
                            // a parameterised bound (`S: Source<i32>`) fixes the trait's own parameters
                            let mut self_subst = self_subst.clone();
                            if let Some(shape) = self.traits.get(b) {
                                if let Some((_, _, bargs)) = self.cur_bound_args.iter().find(|(bp, bt, _)| bp == n && bt == b) {
                                    for (g, a) in shape.generics.iter().zip(bargs.iter()) {
                                        self_subst.insert(g.clone(), a.clone());
                                    }
                                }
                            }
                            let fix = |t: &Ty| substitute_type_params(&mark_type_params(t.clone(), &["Self".to_string()]), &self_subst);
                            return Some(FnSig { params: sig.params.iter().map(fix).collect(), ret: fix(&sig.ret), has_default_body: sig.has_default_body, own: Vec::new(), own_bounds: Vec::new() });
                        }
                    }
                }
                None
            }
            // Phase 11a: impls on primitive types (`impl Trait for i32`) are keyed by
            // the primitive's name, so `i32`, `bool`, ... resolve like named types.
            other => {
                let type_name: &String = &match other {
                    Ty::Named(n) | Ty::Generic(n, _) => n.clone(),
                    o => o.to_string(),
                };
                let impls = self.impls_by_type.get(type_name)?;
                // Inherent methods (`impl Type { ... }`, no trait) take
                // precedence over trait-provided methods of the same
                // name -- the usual method-resolution order. This is
                // also what makes `ImplRecord::trait_name` an actually-
                // consumed piece of information rather than write-only
                // (caught proactively via `grep -n "\.trait_name\b"`
                // returning nothing before this fix, same discipline as
                // Phase 3's `self.enums` catch).
                impls.iter().find(|r| r.trait_name.is_none())
                    .and_then(|r| r.methods.get(name).cloned())
                    .or_else(|| impls.iter().find_map(|r| r.methods.get(name).cloned()))
                    // Phase 11a: a trait's default method (Document 7 §4.3) that
                    // the impl did not override, with `Self` = the impl's type.
                    .or_else(|| {
                        let self_subst: HashMap<String, Ty> = std::iter::once(("Self".to_string(), Ty::Named(type_name.clone()))).collect();
                        impls.iter().find_map(|r| {
                            let tn = r.trait_name.as_ref()?;
                            let shape = self.traits.get(tn)?;
                            let sig = shape.methods.get(name)?;
                            if !sig.has_default_body {
                                return None;
                            }
                            let mut self_subst = self_subst.clone();
                            for (g, a) in shape.generics.iter().zip(r.trait_args.iter()) {
                                self_subst.insert(g.clone(), a.clone());
                            }
                            let fix = |t: &Ty| substitute_type_params(&mark_type_params(t.clone(), &["Self".to_string()]), &self_subst);
                            Some(FnSig { params: sig.params.iter().map(fix).collect(), ret: fix(&sig.ret), has_default_body: true, own: Vec::new(), own_bounds: Vec::new() })
                        })
                    })
            }
        }
    }

    fn field_type(&mut self, base: &Ty, field: &str, ctx: &str) -> Ty {
        // Auto-deref through `&T` / `borrow T` (Phase 9; see `strip_refs`).
        if let Ty::Ref(_, inner) = base {
            let inner = (**inner).clone();
            return self.field_type(&inner, field, ctx);
        }
        if let Ty::Named(n) = base {
            if let Some(shape) = self.structs.get(n) {
                for (fname, fty) in &shape.fields {
                    if fname == field {
                        return fty.clone();
                    }
                }
                self.errors.push(TypeError {
                    message: format!("struct `{}` has no field `{}`", n, field),
                    context: ctx.into(),
                });
                return Ty::Unit;
            }
        }
        if let Ty::Generic(n, args) = base {
            if n == "ActorRef" {
                self.errors.push(TypeError {
                    message: format!("`{}` has no field `{}`: the state of an actor is not accessible from outside; the only way to interact with an actor is `r.send(message)` (Document 12 §8, §11.5)", base, field),
                    context: ctx.into(),
                });
                return Ty::Unit;
            }
            if let Some(shape) = self.structs.get(n).cloned() {
                let subst: HashMap<String, Ty> = generic_subst(&shape.generics, args);
                for (fname, fty) in &shape.fields {
                    if fname == field {
                        return substitute_type_params(fty, &subst);
                    }
                }
                self.errors.push(TypeError {
                    message: format!("struct `{}` has no field `{}`", n, field),
                    context: ctx.into(),
                });
                return Ty::Unit;
            }
        }
        // Phase 10: positional access on a tuple (`pair.0`, Document 5 §3.2)
        // used to fall through to the silent `()` below.
        if let Ty::Tuple(ts) = base {
            if let Ok(i) = field.parse::<usize>() {
                if let Some(t) = ts.get(i) {
                    return t.clone();
                }
            }
            self.errors.push(TypeError {
                message: format!("tuple `{}` has no field `{}`", base, field),
                context: ctx.into(),
            });
            return Ty::Unit;
        }
        // Base type not a known struct (could be a module path result,
        // a foreign/unregistered generic, etc.) -- don't fabricate an
        // error for cases outside this phase's scope.
        self.saw_unresolved = true;
        Ty::Unit
    }
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

fn pattern_has_array(p: &Pattern) -> bool {
    match p {
        Pattern::Array(..) => true,
        Pattern::Tuple(v) | Pattern::TupleStruct(_, v) | Pattern::Or(v) => v.iter().any(pattern_has_array),
        _ => false,
    }
}


// ---------------------------------------------------------------------------
// Phase 12 M3: tasks, `Send` and `Sync` (Document 12 §11.2, §11.3, §11.7)
// ---------------------------------------------------------------------------

/// `JoinHandle<T>` (Doc 12 §11.2).
pub fn join_handle_item(t: &Ty) -> Option<Ty> {
    match t {
        Ty::Generic(n, a) if n == "JoinHandle" && a.len() == 1 => match &a[0] {
            GenericArg::Type(x) => Some(x.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn exp_dyn_name(tr: &str, targs: &[Ty], bits: u8) -> String {
    Ty::DynTrait(tr.to_string(), targs.to_vec(), bits).to_string()
}

/// Does `ty` contain a reference that is not a `'static` string view?
fn ty_borrows(ty: &Ty) -> bool {
    match ty {
        Ty::Ref(_, i) => !matches!(**i, Ty::Str),
        Ty::Array(i) | Ty::Fixed(i, _) | Ty::OptionTy(i) | Ty::RawPtr(_, i) => ty_borrows(i),
        Ty::Tuple(v) => v.iter().any(ty_borrows),
        Ty::ResultTy(a, b) => ty_borrows(a) || ty_borrows(b),
        Ty::Generic(_, a) => a.iter().any(|g| matches!(g, GenericArg::Type(t) if ty_borrows(t))),
        _ => false,
    }
}

impl TypeChecker {
    /// Why `ty` is not `Send` (Doc 12 §11.7), or `None` when it is. The text names the type.
    pub fn not_send_reason(&self, ty: &Ty) -> Option<String> {
        let mut seen = std::collections::HashSet::new();
        self.auto_trait_walk(ty, true, &mut seen).map(|(off, why)| {
            if &off == ty {
                format!("`{}` cannot be sent between threads: {}", ty, why)
            } else {
                format!("`{}` cannot be sent between threads: it contains `{}`: {}", ty, off, why)
            }
        })
    }

    /// `want_send`: check `Send` (true) or `Sync` (false). `Some((offending type, why))` on failure.
    fn auto_trait_walk(&self, ty: &Ty, want_send: bool, seen: &mut std::collections::HashSet<String>) -> Option<(Ty, String)> {
        let kind = if want_send { "Send" } else { "Sync" };
        match ty {
            Ty::RawPtr(..) => Some((ty.clone(), format!("a raw pointer is not `{}`", kind))),
            Ty::DynTrait(n, _, bits) => {
                if want_send && bits & 1 == 0 {
                    Some((ty.clone(), format!("`dyn {}` carries no `+ Send` guarantee: write `dyn {} + Send` (Document 7 §9.10)", n, n)))
                } else if !want_send && bits & 2 == 0 {
                    Some((ty.clone(), format!("`dyn {}` carries no `+ Sync` guarantee: write `dyn {} + Sync` (Document 7 §9.10)", n, n)))
                } else {
                    None
                }
            }
            Ty::Fn(..) => {
                if want_send {
                    Some((ty.clone(), "a function value may capture data that is not `Send`; give the task the closure literal itself".into()))
                } else {
                    None
                }
            }
            Ty::Ref(_, inner) => {
                // `borrow T` is `Send` iff `T` is `Sync`
                self.auto_trait_walk(inner, false, seen)
            }
            Ty::Array(i) | Ty::Fixed(i, _) | Ty::OptionTy(i) => self.auto_trait_walk(i, want_send, seen),
            Ty::Tuple(v) => v.iter().find_map(|t| self.auto_trait_walk(t, want_send, seen)),
            Ty::ResultTy(a, b) => self.auto_trait_walk(a, want_send, seen).or_else(|| self.auto_trait_walk(b, want_send, seen)),
            Ty::Generic(n, args) => {
                let targs: Vec<&Ty> = args.iter().filter_map(|g| if let GenericArg::Type(t) = g { Some(t) } else { None }).collect();
                match n.as_str() {
                    "Rc" => Some((ty.clone(), format!("its reference count is not atomic (use `Arc<T>` to share between threads)"))),
                    "Weak" => {
                        let is_arc = matches!(args.get(1), Some(GenericArg::Type(Ty::Named(k))) if k == "Arc");
                        if is_arc {
                            targs.first().and_then(|t| self.auto_trait_walk(t, true, seen).or_else(|| self.auto_trait_walk(t, false, seen)))
                        } else {
                            Some((ty.clone(), "a weak pointer to an `Rc` shares a reference count that is not atomic".into()))
                        }
                    }
                    "Arc" => {
                        let inner = targs.first()?;
                        // `Arc<T>` is Send and Sync iff `T` is Send + Sync
                        self.auto_trait_walk(inner, true, seen).or_else(|| self.auto_trait_walk(inner, false, seen)).map(|(off, why)| {
                            if &off == *inner {
                                (ty.clone(), format!("`Arc<T>` needs `{}` to be `Send + Sync`, but {}", inner, why))
                            } else {
                                (off, why)
                            }
                        })
                    }
                    "Box" | "Generator" | "JoinHandle" | "Future" => targs.first().and_then(|t| self.auto_trait_walk(t, want_send, seen)),
                    // `Atomic<T>` is `Sync`, and `Send` when `T` is (Document 14 §9.4). `Atomic<*mut T>` is both
                    // `Send` and `Sync` when `T` is `Send` (ruling of 2026-11-19): the atomic only hands out a
                    // pointer value, dereferencing it is `unsafe`. A plain `*mut T` stays non-`Send`.
                    // `Mutex<T>` / `RwLock<T>` are `Send` and `Sync` when `T` is `Send` (Document 14 §9.3, §9.5)
                    "Mutex" | "RwLock" if !self.structs.contains_key(n.as_str()) => {
                        let inner = targs.first()?;
                        self.auto_trait_walk(inner, true, seen).map(|(_, why)| {
                            (ty.clone(), format!("`{}` is `{}` only when `{}` is `Send` (Document 14 §9.3): {}", ty, kind, inner, why))
                        })
                    }
                    // `Sender<T>` / `Receiver<T>` are `Send` and `Sync` when `T` is `Send` (Document 12 §11.13 item 2)
                    "Sender" | "Receiver" if !self.structs.contains_key(n.as_str()) => {
                        let inner = targs.first()?;
                        self.auto_trait_walk(inner, true, seen).map(|(_, why)| {
                            (ty.clone(), format!("`{}` is `{}` only when the message type `{}` is `Send` (Document 12 §11.13): {}", ty, kind, inner, why))
                        })
                    }
                    // a guard must be released by the thread that took the lock (Document 14 §9.1)
                    "MutexGuard" | "RwLockReadGuard" | "RwLockWriteGuard" if !self.structs.contains_key(n.as_str()) => Some((
                        ty.clone(),
                        format!("a lock guard (`{}`) must be released by the thread that took the lock, so it is not `{}` (Document 14 §9.1); a future that holds one across an `await` is therefore not `Send`", ty, kind),
                    )),
                    "Atomic" => {
                        let inner = targs.first()?;
                        if let Ty::RawPtr(_, pointee) = inner {
                            self.auto_trait_walk(pointee, true, seen).map(|(_, why)| {
                                (ty.clone(), format!("`{}` is `{}` only when the pointee `{}` is `Send` (Document 14 §9.4): {}", ty, kind, pointee, why))
                            })
                        } else if want_send {
                            self.auto_trait_walk(inner, true, seen)
                        } else {
                            None
                        }
                    }
                    // an actor reference is a handle on a mailbox: always `Send` and `Sync` (Document 12 §11.5)
                    "ActorRef" => None,
                    _ => {
                        let key = format!("{}#{}", ty, kind);
                        if !seen.insert(key) {
                            return None;
                        }
                        if let Some(sh) = self.structs.get(n) {
                            let subst = generic_subst(&sh.generics, args);
                            return sh.fields.iter().find_map(|(_, ft)| self.auto_trait_walk(&substitute_type_params(ft, &subst), want_send, seen));
                        }
                        if let Some(en) = self.enums.get(n) {
                            let subst = generic_subst(&en.generics, args);
                            return en.variants.iter().find_map(|(_, fs)| fs.iter().find_map(|ft| self.auto_trait_walk(&substitute_type_params(ft, &subst), want_send, seen)));
                        }
                        None
                    }
                }
            }
            Ty::Named(n) if n == "SpinlockGuard" && !self.structs.contains_key("SpinlockGuard") => Some((
                ty.clone(),
                format!("a lock guard (`SpinlockGuard`) must be released by the thread that took the lock, so it is not `{}` (Document 14 §9.1)", kind),
            )),
            Ty::Named(n) => {
                if !seen.insert(format!("{}#{}", n, kind)) {
                    return None;
                }
                if let Some(sh) = self.structs.get(n) {
                    return sh.fields.iter().find_map(|(_, ft)| self.auto_trait_walk(ft, want_send, seen));
                }
                if let Some(en) = self.enums.get(n) {
                    return en.variants.iter().find_map(|(_, fs)| fs.iter().find_map(|ft| self.auto_trait_walk(ft, want_send, seen)));
                }
                None
            }
            _ => None,
        }
    }

    /// The `async fn` a call expression invokes (`f(..)`, `Type::f(..)`, `x.method(..)`), if known.
    /// Actors that define a handler called `name`, when two or more do (the compiler adds a marker
    /// function `__ambiguous_msg$name$A$B` for each such name, Phase 12 M5).
    /// `enum E has no variant v`, worded for an actor's message type when `E` is an actor.
    fn no_variant_message(&self, en: &str, vn: &str) -> String {
        if self.functions.contains_key(&format!("__actor_dispatch_{}", en)) {
            format!("actor `{}` has no handler `{}` (its handlers are the `on` blocks of the actor; Document 12 §11.5)", en, vn)
        } else {
            format!("enum `{}` has no variant `{}`", en, vn)
        }
    }

    fn ambiguous_message(&self, name: &str) -> Option<Vec<String>> {
        let prefix = format!("__ambiguous_msg${}$", name);
        self.functions.keys().find_map(|k| k.strip_prefix(&prefix).map(|r| r.split('$').map(|x| x.to_string()).collect()))
    }

    fn async_callee_key(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Paren(i) => self.async_callee_key(i),
            Expr::Call { callee, .. } => match callee.as_ref() {
                Expr::Ident(n) if self.async_fns.contains(n) => Some(n.clone()),
                Expr::Path(p) if p.len() == 2 => {
                    let k = format!("{}::{}", p[0], p[1]);
                    self.async_fns.contains(&k).then_some(k)
                }
                _ => None,
            },
            Expr::MethodCall { receiver, name, .. } => {
                let rt = self.expr_types.get(&(receiver.as_ref() as *const Expr as usize))?;
                let mut t = rt;
                while let Ty::Ref(_, i) = t {
                    t = i;
                }
                match t {
                    Ty::Named(n) | Ty::Generic(n, _) => {
                        let k = format!("{}::{}", n, name);
                        self.async_fns.contains(&k).then_some(k)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Why the future of `async fn key` is not `Send`, following the futures it awaits.
    fn future_not_send(&self, key: &str, seen: &mut Vec<String>) -> Option<String> {
        if seen.iter().any(|s| s == key) {
            return None;
        }
        seen.push(key.to_string());
        let info = self.future_info.get(key)?;
        if let Some(w) = &info.not_send {
            return Some(w.clone());
        }
        for d in &info.deps {
            if let Some(w) = self.future_not_send(d, seen) {
                return Some(format!("{} (through the future of `{}`)", w, d));
            }
        }
        None
    }

    /// After every body was checked: a spawned future must be `Send`.
    fn resolve_future_spawns(&mut self) {
        let sites = std::mem::take(&mut self.future_spawns);
        for (key, ctx) in sites {
            if let Some(w) = self.future_not_send(&key, &mut Vec::new()) {
                self.errors.push(TypeError {
                    message: format!("the future of `async fn {}` cannot be spawned: it is not `Send`: {}", key, w),
                    context: ctx,
                });
            }
        }
    }

    /// `spawn <closure>` and `thread::spawnOS(<closure>)` (Doc 12 §11.2, §11.3): the operand must be
    /// a zero-parameter closure literal (a block is wrapped by the parser); the task's captured
    /// variables and its result must be `Send` and may not borrow. Yields `JoinHandle<T>`.
    fn check_task_spawn(&mut self, operand: &Expr, what: &str, env: &mut Env, ctx: &str) -> Ty {
        let handle = |t: Ty| Ty::Generic("JoinHandle".into(), vec![GenericArg::Type(t)]);
        let Expr::Closure(c) = operand else {
            // a function item or a `Future<T>` call
            let t = self.check_expr(operand, None, env, ctx);
            let t = self.zonk(&t);
            if let Some(u) = future_item(&t) {
                if what != "spawn" {
                    self.errors.push(TypeError { message: format!("`{}` takes a closure, not a `Future<T>`; use `spawn f()` to run a future on the task pool", what), context: ctx.into() });
                    return handle(u);
                }
                if ty_borrows(&u) {
                    self.errors.push(TypeError { message: format!("the future given to `spawn` produces `{}`, a borrowed reference that may outlive the data it borrows", u), context: ctx.into() });
                }
                if let Some(why) = self.not_send_reason(&u) {
                    self.errors.push(TypeError { message: format!("{} (it is the result of the future given to `spawn`; Document 12 §11.7)", why), context: ctx.into() });
                }
                // Document 12 §11.11 item 5: only a direct `async fn` call is judged exactly; a future
                // that is a variable, parameter, field, element or function-value result is not `Send`
                let mut callee = operand;
                while let Expr::Paren(i) = callee {
                    callee = i;
                }
                let shadowed = matches!(callee, Expr::Call { callee: c, .. } if matches!(c.as_ref(), Expr::Ident(n) if env.get(n).is_some()));
                match self.async_callee_key(operand).filter(|_| !shadowed) {
                    Some(k) => self.future_spawns.push((k, ctx.to_string())),
                    None => {
                        self.errors.push(TypeError {
                            message: format!("the future given to `spawn` is not `Send`: it is not a direct `async fn` call, so the compiler cannot see what it holds across its suspension points (it could hold an `Rc`); pass the async call itself to `spawn`, e.g. `spawn work(x)` (Document 12 §11.11)"),
                            context: ctx.into(),
                        });
                    }
                }
                return handle(u);
            }
            let msg = match &t {
                Ty::Fn(ps, r) if ps.is_empty() && (matches!(operand, Expr::Path(_)) || matches!(operand, Expr::Ident(n) if env.get(n).is_none())) => {
                    return handle((**r).clone());
                }
                _ => format!("`{}` takes a block, a closure literal (`|| {{ .. }}`), the name of a function or a call of an `async fn`, found a value of type `{}`", what, t),
            };
            self.errors.push(TypeError { message: msg, context: ctx.into() });
            return handle(Ty::Unit);
        };
        if !c.params.is_empty() {
            self.errors.push(TypeError { message: format!("the closure given to `{}` takes no parameters, but it declares {}", what, c.params.len()), context: ctx.into() });
        }
        let ct = self.check_expr(operand, None, env, ctx);
        let result = match self.zonk(&ct) {
            Ty::Fn(_, r) => *r,
            _ => Ty::Unit,
        };
        // captured variables
        for name in crate::desugar::closure_free_names(c, self.function_names()) {
            let Some(vt) = env.get(&name).cloned() else { continue };
            let vt = self.zonk(&vt);
            if ty_borrows(&vt) {
                self.errors.push(TypeError {
                    message: format!("`{}` has type `{}`, a borrowed reference: the task given to `{}` may outlive the data it borrows; give the task an owned value or an `Arc`", name, vt, what),
                    context: ctx.into(),
                });
                continue;
            }
            if future_item(&vt).is_some() || generator_item(&vt).is_some() {
                self.errors.push(TypeError {
                    message: format!("`{}` has type `{}` and is captured by the task given to `{}`: it is not `Send` because the compiler cannot see what a future or generator held in a variable keeps alive across its suspension points; pass the async call itself to `spawn` (Document 12 §11.11)", name, vt, what),
                    context: ctx.into(),
                });
                continue;
            }
            if let Some(why) = self.not_send_reason(&vt) {
                self.errors.push(TypeError { message: format!("{} (captured as `{}` by the task given to `{}`; Document 12 §11.7)", why, name, what), context: ctx.into() });
            }
        }
        let result = self.zonk(&result);
        if let Some(why) = self.not_send_reason(&result) {
            self.errors.push(TypeError { message: format!("{} (it is the result of the task given to `{}`; Document 12 §11.7)", why, what), context: ctx.into() });
        }
        handle(result)
    }
}
