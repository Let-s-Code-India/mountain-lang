//! Borrow Checker — Phase 6 (Document 25 §2.3), extended in Phase 7
//! with closure capture-mode inference (Document 10 §4.3).
//!
//! Implements Document 6 (Ownership, Borrowing & Lifetimes) and, as of
//! Phase 7, Document 10 §1–4 (function/closure ownership semantics) as
//! a standalone semantic-analysis pass, run after (and independent of)
//! `types::TypeChecker`. Per Document 25 §3 Rule 4 ("the borrow checker
//! is foundational... and never bypassed"), this is scoped to be a
//! real, sound implementation of the specific rules Document 6 states —
//! not a stub, and not a full general-purpose Polonius-equivalent
//! region-inference engine either (Document 17 §4.4 names that as the
//! eventual reference implementation strategy; this is a deliberately
//! bounded, documented approximation of it — see the module-level
//! "Scope and soundness notes" below and PROGRESS.md for the exact
//! reasoning, since a naive lexical-only checker is explicitly called
//! out in Document 17 §4.4 as *incorrectly rejecting valid code*, which
//! this pass is built specifically to avoid for the concrete cases
//! Document 6 §8 requires).
//!
//! ## What this pass checks
//!
//! 1. **Move semantics** (Document 6 §2, §4): a non-`copy` binding used
//!    after being moved (via `let b = a;` or passed by-value into a
//!    function call whose parameter has no `borrow`/`borrow mut`
//!    ownership modifier) is rejected.
//! 2. **Copy-type transitivity** (Document 6 §4.2): a struct is only
//!    Copy if explicitly marked `@copy` (Document 3/6 define the
//!    `copy` keyword's *meaning* but never show a concrete
//!    struct-level marking syntax — grounded here in the existing,
//!    general `@attribute` mechanism Document 23 §14 already defines
//!    for prefixing any item, rather than inventing new syntax; see
//!    PROGRESS.md, flagged for sign-off) AND every field is itself
//!    Copy, computed by fixed-point over the struct registry so nested
//!    `@copy` structs compose correctly.
//! 3. **The aliasing rule** (Document 6 §3.1): at any program point, a
//!    place has either any number of active shared (`borrow`) borrows,
//!    or exactly one active mutable (`borrow mut`) borrow — never both.
//! 4. **Non-lexical borrow liveness** (Document 6 §3.2): a borrow's
//!    live range ends at its last actual textual use within its
//!    enclosing block, not at the block's closing brace — see "Strict
//!    NLL, not a conservative approximation" below for the precise
//!    rule used.
//! 5. **Escaping references** (Document 6 §5.1): a `let` binding
//!    initialized from a call to a function whose signature both takes
//!    and returns reference (`&`/`Type::Ref`) values is tracked as
//!    (conservatively) borrowing from every `borrow`-argument passed at
//!    that call site; using that binding after any one of those source
//!    places has gone out of scope is rejected.
//! 6. **Closure capture-mode inference** (Document 10 §4.3, Phase 7): a
//!    closure's free (outer-scope) variables are inferred as captured
//!    by shared borrow (read-only body usage), mutable borrow (assigned
//!    to anywhere in the body), or move (the `move` keyword, which
//!    forces ownership transfer for every capture unconditionally).
//!    Non-move captures reuse the exact same borrow-aliasing (§3.1/
//!    §3.2) and escaping-reference (§5.1) machinery as a named `let r =
//!    borrow x;` — a closure bound to a name is tracked as borrowing
//!    from its captures for as long as *that name* is used, so using
//!    the closure after a captured source has gone out of scope is
//!    rejected by the same mechanism, not a closure-specific one
//!    (Document 25 §2.3's Phase 7 exit criteria).
//!
//! ## Scope and soundness notes (read before extending this pass)
//!
//! - **Strict NLL, not a conservative approximation.** A borrow's
//!   last-use is computed by scanning the *directly enclosing block's*
//!   statement list (including its tail expression, and recursing into
//!   any nested blocks/branches those statements contain -- see the
//!   next bullet) for the LATEST textual read of its binding name,
//!   wherever in the block that read occurs -- before or after any
//!   other point being checked against. If genuinely no read is found
//!   anywhere in the block, the borrow's live range is just its own
//!   creation point: it is already dead by the very next statement. This directly matches Document 6
//!   §3.1's own corrected note: an update to that example clarified
//!   that a never-read borrow must NOT be treated as blocking a later
//!   conflicting borrow (real NLL, and real rustc, correctly accept
//!   that case, since an unread borrow has a zero-length live range),
//!   and reshaped the example so `ref1`/`ref2` both have genuine later
//!   reads (`ref1` before `ref3`, `ref2` after it) that make the
//!   rejection real under strict last-use semantics rather than
//!   requiring a conservative "unread borrows live to block end"
//!   fallback. An earlier revision of this pass used exactly that
//!   conservative fallback specifically to reconcile what was, at the
//!   time, a genuine tension between §3.1's and §3.2's stated outcomes
//!   under the *original, since-corrected* wording of §3.1 -- once the
//!   spec's own example was fixed, the conservative fallback was no
//!   longer needed (or correct) and was removed; this pass now
//!   implements the same strict, non-lexical last-use rule uniformly,
//!   with no special-casing for the unread case. Verified against both
//!   the §3.1 (rejected) and §3.2 (accepted) examples directly (see
//!   `tests/borrow_checks.rs`), including a check that a genuinely
//!   dead (truly never read) borrow does NOT block a later conflicting
//!   one (`doc6_s3_1_unread_borrow_does_not_block_later_mutable_borrow`).
//! - **Reads are found via full recursive descent, not a shallow
//!   same-block scan.** `compute_last_use` scans the borrow's directly
//!   enclosing block's own statement list, but each statement is
//!   checked via `stmt_reads_ident`/`expr_reads_ident`, which recurse
//!   arbitrarily deep into nested blocks, `if`/`match` arms, loop
//!   bodies, and closure bodies wherever they appear as part of a
//!   later statement -- so a read of a borrow-holding binding from
//!   inside a nested construct (as long as it's still part of the same
//!   enclosing block's statement tree, which is the only place it
//!   could legally appear anyway, per ordinary lexical scoping) IS
//!   found. The one deliberate exception is `spawn`/`select`/`query`
//!   bodies, whose internal syntax isn't otherwise analyzed anywhere in
//!   this pass (deferred to Phases 12/18/20) -- rather than risk a
//!   missed read there under strict NLL (see `expr_reads_ident`'s own
//!   doc comment), they're conservatively treated as "might read
//!   anything".
//! - **Branches are checked, not merged.** `if`/`match` arms and loop
//!   bodies are each borrow-checked independently against a *snapshot*
//!   of the state at entry, so a real violation *within* one branch is
//!   still caught, but a branch's moves/borrows do not propagate to
//!   sibling branches or to code after the construct. Document 6 §8's
//!   required verification cases are all straight-line code with no
//!   branching, so this doesn't affect any of them; it is an explicit,
//!   documented scope limit for anything beyond those cases (e.g. a
//!   variable moved unconditionally inside one `if` arm and then used
//!   after the `if` is NOT currently flagged — a known gap, not a
//!   silent wrong answer).
//! - **Move-checking is precise only for the patterns Document 6 §2/§4
//!   actually shows**: bare identifier-to-identifier moves
//!   (`let b = a;`) and by-value call-argument moves (`consume(alice)`
//!   where the callee's parameter has no `borrow`/`borrow mut`
//!   modifier), plus Copy-struct transitivity (§4.2). A binding
//!   initialized from any other expression shape this pass can't
//!   syntactically classify (a call to a function whose return type
//!   isn't obviously non-Copy, a method call, a binary/cast expression,
//!   etc.) is intentionally left move-*unchecked* — its later reuse is
//!   never flagged — rather than guessing at a type this pass has no
//!   real inference engine to compute. This mirrors an existing,
//!   already-established precedent in `types.rs` itself (`MethodCall`'s
//!   unknown-method case: "stays silent rather than fabricating a
//!   false error" when there isn't enough static information) — the
//!   same "stay silent over fabricate" principle applied to move
//!   analysis specifically. This is a genuine, real gap relative to
//!   full move-checking (e.g. `let a = makeString(); let b = a;
//!   print(a);` is NOT caught if `makeString`'s String-ness isn't
//!   otherwise evident) — explicitly flagged here and in PROGRESS.md,
//!   not silently shipped as if it were complete. Building full
//!   move-checking would require duplicating (or exposing/sharing)
//!   `types.rs`'s real type-inference engine; deliberately not done in
//!   Phase 6 to avoid a second, potentially-divergent type system and
//!   to avoid touching the already-verified Phase 3–5 `types.rs` code.
//!   For the same reason, a non-Copy variable used twice as different
//!   *field values inside one struct literal* (`Line { a: p1, b: p1 }`
//!   where `Point` is NOT Copy) is not flagged as a double-move either
//!   — struct-literal field values are walked for already-moved/
//!   escaping-reference reads (via the ordinary `check_expr` recursion)
//!   but, unlike a bare `let`/call-argument identifier, are not run
//!   through the move-*marking* path at all. A real gap, not a silent
//!   wrong answer: it only means such a case is under-checked, never
//!   that genuinely safe code gets rejected.
//! - **Closure capture-mode inference stops short of Rust's real
//!   Fn/FnMut/FnOnce trait inference for one specific, narrower case:**
//!   a non-`move` closure whose body genuinely NEEDS ownership of
//!   a captured non-Copy variable (e.g. passing it by value into
//!   something that consumes it, more than once, or in a way real
//!   Mountain semantics could only satisfy by moving) is still treated
//!   as capturing it by borrow, since `move` wasn't written. A fully
//!   faithful implementation would either infer `move` automatically
//!   for such a capture or reject the closure; this pass does neither
//!   — it silently accepts it as a borrow. (An earlier, broader version
//!   of this gap — where the ordinary call-argument move-check
//!   [Document 6 §4.1] would fire DURING a closure body's walk and
//!   incorrectly mark an outer non-Copy variable as moved even for a
//!   closure that only *reads* it, e.g. `|| print(someString)`, the
//!   same shape as Document 10 §4.3's own `|| print(count)` example but
//!   with a non-Copy type — was found and fixed at the root, in
//!   `mark_moved` itself: see its doc comment. That was a real
//!   false-positive risk on ordinary code, not just an edge case, so it
//!   was fixed rather than merely documented. What remains here is
//!   narrower: under-detection of a genuinely-needed move, which can
//!   only cause this pass to accept something a fully faithful checker
//!   might reject — never the reverse.) Not exercised by any of
//!   Document 10 §4.3's own three examples, which either only read/
//!   mutate Copy values or use explicit `move` for the one case that
//!   needs ownership.
//! - **A move is never checked against active borrows of the same
//!   place** (found while tracing Phase 7's tests, but a pre-existing
//!   Phase 6 gap, not something Phase 7 introduced -- Document 6 §8's
//!   own required cases never exercise it either). Concretely:
//!   `let r = borrow x; /* r still genuinely needed later */ let y =
//!   x;` moves `x` out from under `r` without complaint, since
//!   move-marking (`check_call_args`'s and `classify_initializer`'s
//!   Ident arms) never consults `place_borrows` at all -- only
//!   borrow-vs-borrow conflicts (§3.1) and borrow-vs-scope-end (§5.1)
//!   are checked, not move-vs-active-borrow. A real gap in the
//!   direction that matters (could accept something genuinely unsound
//!   in principle), but wasn't introduced or worsened by Phase 7 and
//!   isn't exercised by any test in this series; noted here rather than
//!   left implicit now that it's been noticed, and left for a future
//!   phase to close properly (likely needs `place_borrows` consulted
//!   from the move-marking paths, symmetric to how `register_borrow`
//!   already consults it from the borrow-creation side).
//!
//! None of the above scope limits affect Document 6 §8's five required
//! verification cases — each is traced by a dedicated test in
//! `tests/borrow_checks.rs` and passes exactly as the document states.
//! Document 10 §4.3's three capture-mode examples and the Phase 7
//! escaping-closure exit-criteria case are traced by dedicated tests in
//! `tests/closures.rs`.

use crate::ast::*;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct BorrowError {
    pub message: String,
    pub context: String,
}

impl std::fmt::Display for BorrowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "borrow error in `{}`: {}", self.context, self.message)
    }
}

// ---------------------------------------------------------------
// Registration: struct Copy-ness (Document 6 §4.2) + function ref-shape
// (Document 6 §5.1's escaping-reference heuristic)
// ---------------------------------------------------------------

/// Only the one fact `escaping_borrow_sources` (Document 6 §5.1) needs
/// per function: whether its return type is reference-shaped. Param
/// ownership/type shapes aren't separately tracked here -- the
/// heuristic looks at what's actually passed as `borrow`/`borrow mut`
/// at each call site instead (see `escaping_borrow_sources`), which is
/// both simpler and a direct match for Document 6 §5.1's own example
/// (`longest(borrow a, borrow b)`).
#[derive(Debug, Clone)]
struct FnRefShape {
    ret_is_ref: bool,
}

pub struct BorrowChecker {
    struct_copy: HashMap<String, bool>,
    struct_fields: HashMap<String, Vec<Type>>,
    functions: HashMap<String, FnRefShape>,
    /// `import "js"` functions: indices of their function-value parameters (Phase 15 M5 Task 0, register 204)
    js_fn_params: HashMap<String, Vec<usize>>,
    /// Addresses of expressions whose type owns heap memory (from the type checker, Phase 11c).
    owning: std::collections::HashSet<usize>,
    /// Addresses of expressions of function type `fn(..) -> ..` (Phase 12 M1).
    fn_exprs: std::collections::HashSet<usize>,
    join_receivers: std::collections::HashSet<usize>,
    /// Calls that return a lock guard (Phase 13 M2): the guard is tied to the lock it came from.
    guard_exprs: std::collections::HashSet<usize>,
    /// Which elements of each tuple-typed expression are `Copy` (Phase 13 M3).
    tuple_copy: HashMap<usize, Vec<bool>>,
    /// Capture analysis of every closure literal, by AST address (Phase 12 M1).
    pub closure_info: HashMap<usize, ClosureInfo>,
    pub errors: Vec<BorrowError>,
}

impl BorrowChecker {
    pub fn new() -> Self {
        BorrowChecker {
            struct_copy: HashMap::new(),
            struct_fields: HashMap::new(),
            functions: HashMap::new(),
            js_fn_params: HashMap::new(),
            owning: std::collections::HashSet::new(),
            fn_exprs: std::collections::HashSet::new(),
            join_receivers: std::collections::HashSet::new(),
            guard_exprs: std::collections::HashSet::new(),
            tuple_copy: HashMap::new(),
            closure_info: HashMap::new(),
            errors: Vec::new(),
        }
    }

    /// Tells the pass which expressions have a function type (Phase 12 M1).
    pub fn set_join_receivers(&mut self, s: std::collections::HashSet<usize>) {
        self.join_receivers = s;
    }

    pub fn set_guard_exprs(&mut self, s: std::collections::HashSet<usize>) {
        self.guard_exprs = s;
    }

    pub fn set_tuple_copy(&mut self, m: HashMap<usize, Vec<bool>>) {
        self.tuple_copy = m;
    }


    pub fn set_fn_exprs(&mut self, fn_exprs: std::collections::HashSet<usize>) {
        self.fn_exprs = fn_exprs;
    }

    /// Tells the pass which expressions have heap-owning types (so their values are move-tracked).
    pub fn set_owning_exprs(&mut self, owning: std::collections::HashSet<usize>) {
        self.owning = owning;
    }

    pub fn check_program(&mut self, program: &Program) {
        self.register_items(&program.items);
        self.compute_struct_copy();
        for item in &program.items {
            self.check_item(item);
        }
    }

    // ---- registration pass ----

    fn register_items(&mut self, items: &[Item]) {
        for item in items {
            match &item.kind {
                ItemKind::Struct(sd) => {
                    let is_copy_attr = item.attrs.iter().any(|a| a.name == "copy");
                    let field_tys: Vec<Type> = match &sd.body {
                        StructBody::Named(fields) => fields.iter().map(|f| f.ty.clone()).collect(),
                        StructBody::Tuple(tys) => tys.clone(),
                        StructBody::Unit => Vec::new(),
                    };
                    self.struct_fields.insert(sd.name.clone(), field_tys);
                    // Seed with the attribute presence; refined to the
                    // real transitive value by `compute_struct_copy`.
                    self.struct_copy.insert(sd.name.clone(), is_copy_attr);
                }
                ItemKind::Fn(f) => {
                    self.register_fn(f);
                }
                ItemKind::Impl(impl_decl) => {
                    for ii in &impl_decl.items {
                        if let ImplItem::Fn(f) = ii {
                            self.register_fn(f);
                        }
                    }
                }
                ItemKind::Mod(m) => self.register_items(&m.items),
                ItemKind::TargetBlock(_, inner) => self.register_items(inner),
                _ => {}
            }
        }
    }

    fn register_fn(&mut self, f: &FnDecl) {
        if f.js_import.is_some() {
            let idx: Vec<usize> = f.params.iter().enumerate().filter(|(_, p)| matches!(p.ty, Type::Fn(..))).map(|(i, _)| i).collect();
            if !idx.is_empty() {
                self.js_fn_params.insert(f.name.clone(), idx);
            }
        }
        let ret_is_ref = matches!(f.return_type, Some(Type::Ref { .. }));
        self.functions.insert(f.name.clone(), FnRefShape { ret_is_ref });
    }

    /// Fixed-point closure over `struct_copy`: a struct only keeps its
    /// `@copy` marking true if every one of its fields is itself Copy,
    /// computed against the *current* map so that a `@copy` struct
    /// containing another `@copy` struct correctly stays Copy, and a
    /// `@copy` struct containing (transitively) a non-Copy field
    /// (Document 6 §4.2's own exact example: a `@copy`-marked struct
    /// with a `String` field) is correctly rejected down to `false`.
    /// Bounded to `struct_fields.len()` iterations, which is always
    /// enough to propagate a `false` through any chain of nesting no
    /// matter the declaration order, and terminates even in the
    /// (otherwise-illegal, infinite-size) case of a struct naming
    /// itself, since `is_copy` only ever monotonically decreases.
    fn compute_struct_copy(&mut self) {
        let iterations = self.struct_fields.len().max(1);
        for _ in 0..iterations {
            let mut changed = false;
            let names: Vec<String> = self.struct_fields.keys().cloned().collect();
            for name in names {
                let currently = *self.struct_copy.get(&name).unwrap_or(&false);
                if !currently {
                    continue; // never marked @copy at all -- stays false
                }
                let fields = self.struct_fields.get(&name).cloned().unwrap_or_default();
                let all_copy = fields.iter().all(|t| self.is_type_copy(t));
                if !all_copy {
                    self.struct_copy.insert(name.clone(), false);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn is_type_copy(&self, ty: &Type) -> bool {
        match ty {
            Type::Primitive(name) => is_primitive_copy_name(name),
            // A reference handle itself is always trivially duplicable
            // (Document 13 §1 describes reference/pointer handles as
            // small, fixed-size stack values) -- copying the reference
            // never copies the underlying owned data it points to.
            Type::Ref { .. } | Type::RawPtr { .. } => true,
            Type::Tuple(ts) => ts.iter().all(|t| self.is_type_copy(t)),
            // `ActorRef<A>` is a plain pointer to the actor (Phase 12 M5): copyable
            Type::Named(name, _) if name == "ActorRef" && !self.struct_copy.contains_key("ActorRef") => true,
            Type::Named(name, _) => *self.struct_copy.get(name).unwrap_or(&false),
            Type::Unit => true,
            // Array/[T], Dyn, Fn, Option, Result, Never, ConstArg:
            // conservatively NOT Copy. `[T]` is explicitly heap-backed
            // per Document 13 §1 rule 3; `Option`/`Result` are
            // ordinary enums (Document 7 §3.2) that may carry
            // non-Copy payloads. Treating them as non-Copy is the
            // sound default -- see the module doc's soundness notes.
            _ => false,
        }
    }

    // ---- checking pass ----

    fn check_item(&mut self, item: &Item) {
        match &item.kind {
            ItemKind::Fn(f) => self.check_fn(f),
            ItemKind::Impl(impl_decl) => {
                for ii in &impl_decl.items {
                    if let ImplItem::Fn(f) = ii {
                        self.check_fn(f);
                    }
                }
            }
            ItemKind::Mod(m) => {
                for inner in &m.items {
                    self.check_item(inner);
                }
            }
            ItemKind::TargetBlock(_, inner) => {
                for inner_item in inner {
                    self.check_item(inner_item);
                }
            }
            _ => {}
        }
    }

    fn check_fn(&mut self, f: &FnDecl) {
        let Some(body) = &f.body else { return };
        // `fc` borrows `self` (as `checker: &BorrowChecker`) for the
        // duration of this block. Scoping that borrow explicitly with
        // `{ }` and moving the accumulated errors out as the block's
        // value means `fc` (and the borrow of `self` it holds) is
        // fully gone before `self` is touched again below -- avoiding
        // any reliance on NLL to determine field-level liveness across
        // FnChecker's `checker` and `errors` fields, which isn't
        // something this pass can verify without a real compiler to
        // check it against.
        let fn_errors = {
            let mut fc = FnChecker {
                checker: self,
                scopes: Vec::new(),
                place_borrows: HashMap::new(),
                capture_stack: Vec::new(),
                ctx: f.name.clone(),
                errors: Vec::new(),
                block_stack: Vec::new(),
                break_acc: Vec::new(),
                next_serial: 0,
                closure_info: HashMap::new(),
                by_ref_closures: std::collections::HashSet::new(),
                ref_params: f.params.iter().filter(|p| matches!(p.ownership, OwnershipMod::Borrow | OwnershipMod::BorrowMut) || matches!(p.ty, Type::Ref { .. })).map(|p| p.name.clone()).collect(),
                ident_is_fn: false,
            };
            fc.scopes.push(Scope::default());
            for p in &f.params {
                let is_copy = if p.name == "self" {
                    false
                } else {
                    match &p.ownership {
                        // A `borrow`/`borrow mut` parameter is a
                        // reference handle -- always Copy per
                        // `is_type_copy`'s Ref arm, and
                        // re-borrowing/aliasing (not moving) is the
                        // only concern for it.
                        OwnershipMod::Borrow | OwnershipMod::BorrowMut => true,
                        _ => fc.checker.is_type_copy(&p.ty),
                    }
                };
                fc.scopes.last_mut().unwrap().bindings.insert(
                    p.name.clone(),
                    Binding { is_copy, moved: false, borrow_sources: Vec::new() },
                );
            }
            fc.check_block(body);
            // the function body's value leaves the function
            if let Some(t) = &body.tail {
                fc.forbid_escaping_borrowing_closure(t);
            }
            (fc.errors, fc.closure_info)
        };
        self.errors.extend(fn_errors.0);
        self.closure_info.extend(fn_errors.1);
    }
}

fn is_primitive_copy_name(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize"
            | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
            | "f32" | "f64" | "bool" | "char"
    )
    // Deliberately excludes "String" (heap-owned, never Copy) and
    // "str"/"&str" (a bare unsized `str` wouldn't appear as an owned
    // local's type; `&str` is a `Type::Ref`, handled by that arm
    // instead of this name-based table).
}

// ---------------------------------------------------------------
// Per-function checking state
// ---------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Binding {
    is_copy: bool,
    moved: bool,
    /// Names of owned places this binding (conservatively) borrows
    /// from, for the Document 6 §5.1 escaping-reference check. Empty
    /// for ordinary owned bindings.
    borrow_sources: Vec<String>,
}

#[derive(Debug, Default)]
struct Scope {
    bindings: HashMap<String, Binding>,
}

/// Per-place borrow-aliasing state (Document 6 §3.1), keyed by the
/// name of the OWNED place being borrowed (e.g. `counter`, `alice`).
/// `last_use_idx` for each active borrower is the statement index (see
/// `FnChecker::check_block`) at/after which that borrow is no longer
/// live -- computed once per `let`-bound borrow via
/// `compute_last_use`, or set to the current statement's own index for
/// a temporary borrow passed directly as a call argument (Document 6
/// §3's `printName(borrow alice)` -- lives only for that one
/// statement). See the module-level "Strict NLL, not a conservative
/// approximation" doc comment for the precise rule and why it's shaped
/// this way.
#[derive(Debug, Default)]
struct PlaceBorrows {
    shared: Vec<(String, usize)>,
    mutable: Option<(String, usize)>,
    /// Phase 12 M0 (Document 6 §9.8, move while borrowed): one record per registered borrow,
    /// remembering which block instance (`serial`) at which nesting depth the borrow was
    /// declared in, so a later move can compare the borrow's last-use index with the
    /// *current statement index of that same block* even when the move sits in a nested block.
    records: Vec<BorrowRec>,
}

#[derive(Debug, Clone)]
struct BorrowRec {
    borrower: String,
    last_use: usize,
    depth: usize,
    serial: usize,
}

/// Tracks which OUTER-scope bindings a closure currently being walked
/// reads or mutates, for Document 10 §4.3's capture-mode inference.
/// `boundary_depth` is `self.scopes.len()` at the moment the closure's
/// OWN scope (holding its params) was pushed -- any binding found at a
/// scope index strictly less than this is genuinely "outer" (a real
/// capture); anything at or above it belongs to the closure itself
/// (its params, or its own `let` locals) and is not a capture. Several
/// frames can be active at once for nested closures; `record_capture_if_outer`
/// updates every frame for which a given binding is outer, so an
/// outer-outer capture used only by an inner closure is still recorded
/// against the enclosing closure(s) too (an approximation of true
/// transitive capture semantics -- adequate for Document 10's own
/// examples, none of which nest closures).
struct CaptureFrame {
    boundary_depth: usize,
    /// name -> needs_mut (true if assigned to anywhere in the body,
    /// via `=` or any compound-assignment operator).
    captures: HashMap<String, bool>,
    /// First-use order of the captured names (deterministic environment layout, Phase 12 M1).
    order: Vec<String>,
    /// Captured names whose (non-`Copy`) value the body moves out.
    moved: std::collections::HashSet<String>,
}

/// How a closure holds one captured variable (Document 10 §4.3, §9.5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapMode {
    /// A shared borrow of the variable.
    Ref,
    /// A mutable borrow: the closure writes the outer variable itself.
    MutRef,
    /// The value moves (or, for a `Copy` type, is copied) into the closure's environment.
    Move,
}

/// What code generation needs to know about one closure literal (Phase 12 M1).
#[derive(Debug, Clone)]
pub struct ClosureInfo {
    /// Captured variables in first-use order.
    pub captures: Vec<(String, CapMode)>,
    /// The body moves a captured value out, so the closure may be called only once.
    pub once: bool,
    /// The closure owns its environment (`move`, or a capture that had to be moved): move-only.
    pub owning: bool,
}

struct FnChecker<'a> {
    checker: &'a BorrowChecker,
    scopes: Vec<Scope>,
    place_borrows: HashMap<String, PlaceBorrows>,
    capture_stack: Vec<CaptureFrame>,
    ctx: String,
    errors: Vec<BorrowError>,
    /// One entry per block currently being checked: (unique serial of that block instance,
    /// index of the statement being checked right now). Phase 12 M0.
    block_stack: Vec<(usize, usize)>,
    /// One entry per enclosing loop: the moved state at every `break` seen so far (F1).
    break_acc: Vec<Option<Vec<HashMap<String, bool>>>>,
    next_serial: usize,
    /// Closure literals of this function by AST address (Phase 12 M1).
    closure_info: HashMap<usize, ClosureInfo>,
    /// Names bound to a closure that borrows locals of this function (`let f = || x;`).
    by_ref_closures: std::collections::HashSet<String>,
    /// parameters that are references (`borrow`, `borrow mut`, `&T`)
    ref_params: std::collections::HashSet<String>,
    ident_is_fn: bool,
}

impl<'a> FnChecker<'a> {
    fn err(&mut self, message: impl Into<String>) {
        self.errors.push(BorrowError { message: message.into(), context: self.ctx.clone() });
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.bindings.get(name))
    }

    fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        self.scopes.iter_mut().rev().find_map(|s| s.bindings.get_mut(name))
    }

    /// Like `lookup`, but returns the scope-stack INDEX the binding
    /// was found at (0 = outermost/function-params scope), needed to
    /// tell whether a name resolves to something outside a closure
    /// currently being walked (Phase 7 capture tracking).
    fn lookup_scope_idx(&self, name: &str) -> Option<usize> {
        self.scopes.iter().enumerate().rev().find_map(|(i, s)| s.bindings.contains_key(name).then_some(i))
    }

    fn is_in_scope(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.bindings.contains_key(name))
    }

    fn mark_moved(&mut self, name: &str) {
        // Phase 7: while inside a closure body being walked for
        // capture-mode analysis, suppress moving a binding that
        // resolves OUTER to the innermost such closure. Deciding
        // whether an outer capture actually gets moved is
        // `apply_closure_captures`'s job, run once, authoritatively,
        // after the whole body has been walked and the real capture
        // mode (borrow vs move) is known -- not this ordinary
        // call-argument/assignment move-logic, which has no idea it's
        // currently inside a closure at all. Without this suppression,
        // an entirely ordinary NON-move closure that only READS a
        // non-Copy outer variable via a plain function call (e.g. `||
        // print(someString)`, the exact same shape as Document 10
        // §4.3's own `|| print(count)` example but with a non-Copy
        // type) would have that call's bare-identifier-argument
        // move-check (Document 6 §4.1) incorrectly move the variable
        // out of the OUTER scope right then, even though the closure
        // is only supposed to borrow it -- a real false-positive
        // rejection of ordinary code, not just a narrow edge case,
        // caught and fixed here before it shipped rather than left as
        // a documented gap. A binding LOCAL to the closure itself
        // (its own params, or its own further-nested locals) is
        // unaffected and still moves normally.
        if let Some(idx) = self.lookup_scope_idx(name) {
            let outer = self.capture_stack.last().map_or(false, |f| idx < f.boundary_depth);
            if outer {
                for frame in self.capture_stack.iter_mut() {
                    if idx < frame.boundary_depth {
                        frame.moved.insert(name.to_string());
                    }
                }
                return;
            }
        }
        self.check_move_against_borrows(name, false);
        if let Some(b) = self.lookup_mut(name) {
            b.moved = true;
        }
    }

    /// Document 6 §9.8 (Phase 12 M0): moving a place while a borrow of it is still live (its
    /// last use is at or after the statement doing the move) is a compile error. For a
    /// `return x` the function ends, so only a borrow used *after* the returning statement
    /// counts as live (`is_return`); everything else also counts a use inside the same
    /// statement (`f(x, r)`).
    fn check_move_against_borrows(&mut self, name: &str, is_return: bool) {
        let Some(pb) = self.place_borrows.get(name) else { return };
        let mut offender: Option<String> = None;
        for rec in &pb.records {
            let Some((serial, cur)) = self.block_stack.get(rec.depth).copied() else { continue };
            if serial != rec.serial {
                continue; // the block that declared this borrow has already ended
            }
            let live = if is_return { rec.last_use > cur } else { rec.last_use >= cur };
            if live {
                offender = Some(rec.borrower.clone());
                break;
            }
        }
        if let Some(who) = offender {
            self.err(format!(
                "cannot move `{}` while it is borrowed (via `{}`) -- the borrow is still used later (Document 6 §9.8)",
                name, who
            ));
        }
    }

    /// Document 6 §3.1 (Phase 12 M1): writing to a variable while a borrow of it (a `borrow`
    /// binding, or a closure that captured it) is still used later is a compile error.
    fn check_assign_against_borrows(&mut self, name: &str) {
        if let Some(idx) = self.lookup_scope_idx(name) {
            if self.capture_stack.last().map_or(false, |f| idx < f.boundary_depth) {
                return; // a write from inside a closure body is that closure's own `MutRef` capture
            }
        }
        let Some(pb) = self.place_borrows.get(name) else { return };
        let mut offender: Option<String> = None;
        for rec in &pb.records {
            let Some((serial, cur)) = self.block_stack.get(rec.depth).copied() else { continue };
            if serial == rec.serial && rec.last_use > cur {
                offender = Some(rec.borrower.clone());
                break;
            }
        }
        if let Some(who) = offender {
            self.err(format!(
                "cannot assign to `{}` while it is borrowed (via `{}`) -- the borrow is still used later (Document 6 §3.1)",
                name, who
            ));
        }
    }

    /// If `name` resolves to a scope OUTER to any closure body
    /// currently being walked, records it as captured by every such
    /// enclosing closure (Document 10 §4.3). A no-op outside any
    /// closure body (`capture_stack` empty) or when `name` isn't found
    /// at all. `mutated` only ever upgrades a capture from read-only to
    /// needs-mut, never the reverse (a later read after a write doesn't
    /// downgrade it).
    fn record_capture_if_outer(&mut self, name: &str, mutated: bool) {
        let Some(idx) = self.lookup_scope_idx(name) else { return };
        for frame in self.capture_stack.iter_mut() {
            if idx < frame.boundary_depth {
                if !frame.captures.contains_key(name) {
                    frame.order.push(name.to_string());
                }
                let entry = frame.captures.entry(name.to_string()).or_insert(false);
                if mutated {
                    *entry = true;
                }
            }
        }
    }

    /// Reading a binding by name: Document 6 §2/§4's move check,
    /// Document 6 §5.1's escaping-reference check, and Document 10
    /// §4.3's capture-mode tracking all funnel through here so every
    /// place an identifier is actually *used* (not just declared) is
    /// covered uniformly.
    /// `use_ident` for an identifier expression: a moved value of function type gets the hint
    /// about `borrow` (Phase 12 M1 follow-up).
    fn use_ident_expr(&mut self, e: &Expr, name: &str) {
        self.ident_is_fn = self.checker.fn_exprs.contains(&(e as *const Expr as usize));
        self.use_ident(name);
        self.ident_is_fn = false;
    }

    fn use_ident(&mut self, name: &str) {
        let (moved, sources) = match self.lookup(name) {
            Some(b) => (b.moved, b.borrow_sources.clone()),
            None => return, // unknown name -- types.rs already reports this
        };
        if moved {
            self.err(format!(
                "use of moved value `{}` -- ownership was transferred to another binding and the original is no longer valid (Document 6 §2/§4){}",
                name,
                if self.ident_is_fn { format!("; pass `borrow {}` to keep using the function value", name) } else { String::new() }
            ));
        }
        for src in &sources {
            if !self.is_in_scope(src) {
                self.err(format!(
                    "`{}` may still reference `{}`, which has already gone out of scope (Document 6 §5.1)",
                    name, src
                ));
            }
        }
        self.record_capture_if_outer(name, false);
    }

    // ---- borrow/place aliasing (Document 6 §3.1, §3.2) ----

    fn expire_place(&mut self, place: &str, at_idx: usize) {
        if let Some(pb) = self.place_borrows.get_mut(place) {
            pb.shared.retain(|(_, last)| *last >= at_idx);
            if let Some((_, last)) = pb.mutable {
                if last < at_idx {
                    pb.mutable = None;
                }
            }
        }
    }

    /// Registers a new borrow of `place` at statement index `at_idx`,
    /// checking Document 6 §3.1's aliasing rule first. `borrower` is
    /// either a real binding name (for a `let`-bound borrow) or a
    /// synthetic label (for a temporary call-argument borrow); either
    /// way it's only used in diagnostics.
    fn register_borrow(&mut self, place: &str, mutable: bool, borrower: &str, last_use_idx: usize, at_idx: usize) {
        self.expire_place(place, at_idx);
        // Read everything needed out of the entry into owned locals
        // FIRST, so the `&mut PlaceBorrows` borrow from `.entry()` is
        // fully released before any `self.err(...)` call below (which
        // needs `&mut self`) -- avoids any ambiguity about whether
        // that borrow's live range would otherwise overlap, rather
        // than relying on NLL to work it out (can't compile-test this
        // locally, so the conservative, unambiguous structure is
        // deliberate here, not just a style preference).
        let pb = self.place_borrows.entry(place.to_string()).or_default();
        let has_shared = !pb.shared.is_empty();
        let existing_mutable = pb.mutable.as_ref().map(|(n, _)| n.clone());
        if mutable {
            if has_shared {
                self.err(format!(
                    "cannot borrow `{}` as mutable (via `{}`) because it is also borrowed as immutable (Document 6 §3.1's aliasing rule)",
                    place, borrower
                ));
                return;
            }
            if let Some(other) = existing_mutable {
                self.err(format!(
                    "cannot borrow `{}` as mutable (via `{}`) more than once at a time -- already mutably borrowed via `{}` (Document 6 §3.1's aliasing rule)",
                    place, borrower, other
                ));
                return;
            }
            self.place_borrows.get_mut(place).unwrap().mutable = Some((borrower.to_string(), last_use_idx));
            self.record_borrow(place, borrower, last_use_idx);
        } else {
            if let Some(other) = existing_mutable {
                self.err(format!(
                    "cannot borrow `{}` as immutable (via `{}`) because it is also borrowed as mutable via `{}` (Document 6 §3.1's aliasing rule)",
                    place, borrower, other
                ));
                return;
            }
            self.place_borrows.get_mut(place).unwrap().shared.push((borrower.to_string(), last_use_idx));
            self.record_borrow(place, borrower, last_use_idx);
        }
    }

    fn record_borrow(&mut self, place: &str, borrower: &str, last_use: usize) {
        if self.block_stack.is_empty() {
            return;
        }
        let depth = self.block_stack.len() - 1;
        let serial = self.block_stack[depth].0;
        let pb = self.place_borrows.entry(place.to_string()).or_default();
        // keep the record list small: drop records of blocks that have ended
        pb.records.push(BorrowRec { borrower: borrower.to_string(), last_use, depth, serial });
    }

    // ---- block/statement walking ----

    fn check_block(&mut self, block: &Block) {
        self.scopes.push(Scope::default());
        let serial = self.next_serial;
        self.next_serial += 1;
        self.block_stack.push((serial, 0));
        for (idx, stmt) in block.stmts.iter().enumerate() {
            self.block_stack.last_mut().unwrap().1 = idx;
            self.check_stmt(stmt, block, idx);
        }
        if let Some(tail) = &block.tail {
            self.block_stack.last_mut().unwrap().1 = block.stmts.len();
            self.check_expr(tail, block, block.stmts.len());
            self.note_closure_move_of(tail);
        }
        self.block_stack.pop();
        self.scopes.pop();
    }

    /// Declares every name `pattern` binds in the current scope. A tuple pattern against a tuple-typed
    /// initializer gives each element its own copy-ness; any other shape stays untracked (`is_copy`).
    fn declare_pattern_bindings(&mut self, pattern: &Pattern, copy: Option<bool>, elems: Option<&Vec<bool>>) {
        match pattern {
            Pattern::Ident(n) | Pattern::Mut(n) => {
                self.scopes.last_mut().unwrap().bindings.insert(n.clone(), Binding { is_copy: copy.unwrap_or(true), moved: false, borrow_sources: Vec::new() });
            }
            Pattern::Tuple(ps) => {
                let elems = elems.filter(|e| e.len() == ps.len());
                for (i, p) in ps.iter().enumerate() {
                    self.declare_pattern_bindings(p, elems.map(|e| e[i]), None);
                }
            }
            Pattern::TupleStruct(_, ps) | Pattern::Or(ps) | Pattern::Array(ps, _) => {
                for p in ps {
                    self.declare_pattern_bindings(p, None, None);
                }
            }
            Pattern::Wildcard | Pattern::Literal(_) => {}
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt, block: &Block, idx: usize) {
        match stmt {
            Stmt::Let { pattern, value, .. } => {
                let name = binding_name(pattern);
                if let Some(v) = value {
                    if let Some(name) = &name {
                        self.declare_binding(name, v, block, idx, /* new_scope */ true);
                    } else {
                        // Destructuring pattern (no trackable name) --
                        // still walk the initializer for its own
                        // internal move/borrow validity even though
                        // the resulting bindings aren't tracked (see
                        // `binding_name`'s doc comment).
                        self.check_expr(v, block, idx);
                        // the names a destructuring `let` binds are declared (so a closure can capture them and
                        // a moved handle is caught); a tuple element is move-tracked by its own type
                        let elems = self.checker.tuple_copy.get(&(v as *const Expr as usize)).cloned();
                        self.declare_pattern_bindings(pattern, None, elems.as_ref());
                    }
                } else if let Some(name) = name {
                    self.scopes.last_mut().unwrap().bindings.insert(
                        name,
                        Binding { is_copy: true, moved: false, borrow_sources: Vec::new() },
                    );
                }
            }
            Stmt::Expr(e) => self.check_expr(e, block, idx),
            Stmt::Return(Some(e)) => {
                self.check_return_value(e, block, idx);
            }
            Stmt::Yield(e) => self.check_moving_operand(e, block, idx),
            Stmt::Break { value: Some(e), .. } => {
                self.check_expr(e, block, idx);
                self.record_break();
            }
            Stmt::Break { value: None, .. } => self.record_break(),
            Stmt::Return(None) | Stmt::Continue { .. } | Stmt::Item(_) => {}
            Stmt::TargetBlock(_, b) => self.check_block(b),
        }
    }

    /// Determines the `Binding` state a `let`/assignment target should
    /// get from its initializer expression, handling the two precise,
    /// documented move-eligible shapes (Document 6 §2/§4.1: bare
    /// identifier moves) plus the escaping-reference source tracking
    /// (§5.1). See the module doc's "Move-checking is precise only
    /// for..." note for exactly what is and isn't covered here.
    fn classify_initializer(&mut self, init: &Expr) -> Binding {
        let mut b = self.classify_initializer_syntactic(init);
        // Phase 11c C3: a value that owns heap memory (`String::from(..)`, a call returning a
        // `Box`, a struct holding a `[T]`, ...) is always moved, whatever expression produced it.
        // The type checker's table says what the initializer's type is.
        if b.is_copy {
            if self.checker.owning.contains(&(init as *const Expr as usize)) {
                b.is_copy = false;
            }
        }
        b
    }

    fn classify_initializer_syntactic(&mut self, init: &Expr) -> Binding {
        match init {
            Expr::Ident(src) => {
                let (src_copy, src_sources) = match self.lookup(src) {
                    Some(b) => (b.is_copy, b.borrow_sources.clone()),
                    None => (true, Vec::new()),
                };
                if !src_copy {
                    self.mark_moved(src);
                }
                Binding { is_copy: src_copy, moved: false, borrow_sources: src_sources }
            }
            Expr::Literal(Literal::Str(_)) | Expr::Literal(Literal::RawStr(_)) => {
                // Document 5 §1: a string literal infers to owned
                // `String` -- heap-owned, not Copy.
                Binding { is_copy: false, moved: false, borrow_sources: Vec::new() }
            }
            Expr::Literal(_) => Binding { is_copy: true, moved: false, borrow_sources: Vec::new() },
            Expr::StructLit { name, .. } => {
                let is_copy = *self.checker.struct_copy.get(name).unwrap_or(&false);
                Binding { is_copy, moved: false, borrow_sources: Vec::new() }
            }
            Expr::Borrow { .. } => Binding { is_copy: true, moved: false, borrow_sources: Vec::new() },
            Expr::Call { callee, args } => {
                // `is_copy: true` here means "not move-tracked", per
                // the module doc's explicit note -- this pass has no
                // real inference engine to determine the call's actual
                // return type, so it stays silent on move-safety for
                // the *result* rather than fabricating a guess (the
                // call's arguments were already fully checked by
                // `check_expr` before `classify_initializer` is ever
                // called -- see `Stmt::Let`/`Expr::Assign` above -- and
                // escaping-reference sources are still tracked here
                // whenever the callee's signature makes that
                // determinable).
                let sources = self.escaping_borrow_sources(callee, args);
                Binding { is_copy: true, moved: false, borrow_sources: sources }
            }
            _ => Binding { is_copy: true, moved: false, borrow_sources: Vec::new() },
        }
    }

    /// Declares or re-assigns `name` from initializer `init`, at
    /// statement index `idx` of `block`. This is the single place that
    /// distinguishes a DIRECT, named `borrow`/`borrow mut` initializer
    /// (which must be registered as a real, persistent borrow with a
    /// properly computed last-use index -- Document 6 §3.1/§3.2) from
    /// every other initializer shape (handled by `classify_initializer`,
    /// which recurses generically via `check_expr` and never itself
    /// registers a *persistent* borrow). Splitting these two paths
    /// here, once, is what avoids a real bug caught while tracing this
    /// pass against Document 6 §3.1 by hand before writing any tests:
    /// naively running the generic `check_expr` walk over a bare `let
    /// r = borrow x;` initializer hits `check_expr`'s own
    /// `Expr::Borrow` arm (meant only as a fallback for borrows
    /// appearing in call-argument or other non-`let` positions) and
    /// registers `r` as an immediately-EXPIRING TEMPORARY borrow
    /// instead of a real, named one -- silently making Document 6
    /// §3.1's required-rejection case incorrectly pass. `new_scope`
    /// selects whether this introduces a brand-new binding (a `let`)
    /// or updates an existing one in place (a plain `name = value;`
    /// re-assignment, e.g. Document 6 §5.1's `result = longest(...);`).
    fn declare_binding(&mut self, name: &str, init: &Expr, block: &Block, idx: usize, new_scope: bool) {
        // a guard bound to a name lives to the end of its block (its drop is at scope end, not at its last use)
        if let Some(root) = guard_root(&self.checker.guard_exprs, init) {
            self.record_borrow(&root, name, block.stmts.len());
        }
        if let Expr::Borrow { mutable, expr: inner } = init {
            if let Expr::Ident(place) = inner.as_ref() {
                self.use_ident(place);
                let last_use = compute_last_use(block, idx, name);
                self.register_borrow(place, *mutable, name, last_use, idx);
                let binding = Binding { is_copy: true, moved: false, borrow_sources: Vec::new() };
                self.install_binding(name, binding, new_scope);
                return;
            }
        }
        if let Expr::Closure(c) = init {
            // Document 10 §4.3: a closure literal bound to a name is
            // itself a value whose "lifetime" (how long it might still
            // be called) is exactly `name`'s own last-use -- so its
            // non-move captures are registered as persistent borrows
            // using `name`'s computed last-use, the exact same
            // machinery a named `let r = borrow x;` uses (Document 6
            // §3.1/§3.2). Setting `borrow_sources` on the closure's own
            // binding additionally reuses Document 6 §5.1's
            // escaping-reference check unchanged: calling/using this
            // closure after any captured source has gone out of scope
            // is rejected by the SAME mechanism, not a separate
            // closure-specific escape hatch (Document 25 §2.3's Phase 7
            // exit criteria).
            let (captures, moved) = self.walk_closure_body_for_captures(c);
            let info = self.apply_closure_captures(init as *const Expr as usize, c, captures, moved, Some(name), block, idx);
            let sources: Vec<String> =
                info.captures.iter().filter(|(n, m)| *m != CapMode::Move || self.ref_params.contains(n)).map(|(n, _)| n.clone()).collect();
            // Phase 12 M1 (Document 10 §9.5): a closure that owns its environment is a move-only
            // value; one that only borrows is freely copyable (it owns nothing).
            let binding = Binding { is_copy: !info.owning, moved: false, borrow_sources: sources.clone() };
            self.install_binding(name, binding, new_scope);
            if !sources.is_empty() {
                self.by_ref_closures.insert(name.to_string());
            }
            return;
        }
        self.check_expr(init, block, idx);
        let binding = self.classify_initializer(init);
        self.install_binding(name, binding, new_scope);
    }

    /// Walks a closure's body to collect which OUTER bindings it reads
    /// or mutates (Document 10 §4.3), via the exact same scope-based
    /// `use_ident`/assignment machinery used for everything else in
    /// this pass -- not a separate free-variable walker. Pushes a
    /// fresh scope holding the closure's own parameters first (Phase 6
    /// left this unscoped, flagged there as a Phase 7 gap: a closure
    /// parameter shadowing an outer, possibly-moved binding's name
    /// could otherwise cause a false positive against the OUTER
    /// binding instead of correctly referring to the closure's own
    /// fresh one).
    fn walk_closure_body_for_captures(&mut self, c: &ClosureExpr) -> (Vec<(String, bool)>, std::collections::HashSet<String>) {
        self.scopes.push(Scope::default());
        let boundary_depth = self.scopes.len() - 1;
        for (pattern, ty) in &c.params {
            if let Some(pname) = binding_name(pattern) {
                let is_copy = ty.as_ref().map_or(true, |t| self.checker.is_type_copy(t));
                self.scopes
                    .last_mut()
                    .unwrap()
                    .bindings
                    .insert(pname, Binding { is_copy, moved: false, borrow_sources: Vec::new() });
            }
        }
        self.capture_stack.push(CaptureFrame {
            boundary_depth,
            captures: HashMap::new(),
            order: Vec::new(),
            moved: std::collections::HashSet::new(),
        });
        match &c.body {
            ClosureBody::Expr(e) => {
                self.check_branch_expr(e);
                self.note_closure_move_of(e);
                self.forbid_escaping_borrowing_closure(e);
            }
            ClosureBody::Block(b) => {
                self.check_branch(b);
                if let Some(t) = &b.tail {
                    self.forbid_escaping_borrowing_closure(t);
                }
            }
        }
        let frame = self.capture_stack.pop().unwrap();
        self.scopes.pop();
        let ordered = frame.order.iter().map(|n| (n.clone(), *frame.captures.get(n).unwrap_or(&false))).collect();
        (ordered, frame.moved)
    }

    /// A value `name` (an identifier used as a block's value or in `return`) leaves the closure
    /// body: if it is a non-`Copy` capture, the body moves it out of the environment.
    fn note_closure_move_of(&mut self, e: &Expr) {
        let mut e = e;
        while let Expr::Paren(i) = e {
            e = i;
        }
        let Expr::Ident(name) = e else { return };
        let Some(idx) = self.lookup_scope_idx(name) else { return };
        if self.lookup(name).map_or(true, |b| b.is_copy) {
            return;
        }
        for frame in self.capture_stack.iter_mut() {
            if idx < frame.boundary_depth {
                frame.moved.insert(name.clone());
            }
        }
    }

    /// Applies the captures collected by `walk_closure_body_for_captures`
    /// to the OUTER scope: `move` closures transfer ownership of every
    /// captured non-Copy binding (Document 10 §4.3 -- unconditional,
    /// regardless of whether the body only reads it); non-`move`
    /// closures register a borrow (shared if only ever read, mutable if
    /// assigned to anywhere in the body) of each captured place -- except a capture
    /// the body moves out (Document 10 §9.5: non-`Copy` captures that must be owned),
    /// which is moved into the closure like under `move`.
    /// `named_as` is the destination binding's name to compute a real,
    /// persistent last-use against (a closure bound via `let`/`=`) --
    /// or `None` for a closure literal used inline (e.g. passed
    /// directly as a call/method argument), whose borrows are then
    /// temporary and expire at the end of the current statement, the
    /// same as a bare `borrow x` call argument (Document 6 §3).
    /// Records and returns the capture analysis for code generation.
    fn apply_closure_captures(
        &mut self,
        key: usize,
        c: &ClosureExpr,
        captures: Vec<(String, bool)>,
        moved: std::collections::HashSet<String>,
        named_as: Option<&str>,
        block: &Block,
        idx: usize,
    ) -> ClosureInfo {
        let mut info = ClosureInfo { captures: Vec::new(), once: false, owning: c.is_move };
        for (name, needs_mut) in captures {
            let src_copy = self.lookup(&name).map(|b| b.is_copy).unwrap_or(true);
            let moves_out = moved.contains(&name) && !src_copy;
            if c.is_move || moves_out {
                if !src_copy {
                    self.mark_moved(&name);
                }
                if moves_out {
                    info.once = true;
                }
                info.owning = true;
                info.captures.push((name, CapMode::Move));
            } else {
                let last_use = match named_as {
                    Some(dest) => compute_last_use(block, idx, dest),
                    None => idx,
                };
                self.register_borrow(&name, needs_mut, named_as.unwrap_or("<closure>"), last_use, idx);
                info.captures.push((name, if needs_mut { CapMode::MutRef } else { CapMode::Ref }));
            }
        }
        if info.captures.is_empty() {
            info.owning = false; // nothing to own: a plain function value
        }
        self.closure_info.insert(key, info.clone());
        info
    }

    /// Phase 12 M1: a closure that borrows variables of this function lives on this function's
    /// frame, so it cannot be returned or stored in a value that may outlive them. A `move`
    /// closure owns its captures and can.
    fn forbid_escaping_borrowing_closure(&mut self, e: &Expr) {
        match e {
            Expr::Paren(i) => self.forbid_escaping_borrowing_closure(i),
            Expr::Closure(_) => {
                if let Some(info) = self.closure_info.get(&(e as *const Expr as usize)) {
                    if let Some((n, _)) = info.captures.iter().find(|(_, m)| *m != CapMode::Move) {
                        let n = n.clone();
                        self.err(format!(
                            "this closure borrows `{}`, which lives only in this function, so the closure cannot be returned or stored beyond it -- write `move |..| ..` to give the closure its own copy (Document 10 §4.3)",
                            n
                        ));
                    }
                }
            }
            Expr::Ident(n) => {
                if self.by_ref_closures.contains(n.as_str()) && self.lookup(n).is_some() {
                    let n = n.clone();
                    self.err(format!(
                        "`{}` is a closure that borrows local variables of this function, so it cannot be returned or stored beyond it -- write `move |..| ..` to give the closure its own copy (Document 10 §4.3)",
                        n
                    ));
                }
            }
            Expr::Block(b) | Expr::Unsafe(b) => {
                if let Some(t) = &b.tail {
                    self.forbid_escaping_borrowing_closure(t);
                }
            }
            Expr::If(i) => self.forbid_escaping_borrowing_closure_if(i),
            Expr::Match(m) => {
                for arm in &m.arms {
                    match &arm.body {
                        MatchArmBody::Expr(x) => self.forbid_escaping_borrowing_closure(x),
                        MatchArmBody::Block(b) => {
                            if let Some(t) = &b.tail {
                                self.forbid_escaping_borrowing_closure(t);
                            }
                        }
                    }
                }
            }
            Expr::Tuple(items) | Expr::Array(items) => {
                for it in items {
                    self.forbid_escaping_borrowing_closure(it);
                }
            }
            Expr::StructLit { fields, .. } => {
                for (_, v) in fields {
                    self.forbid_escaping_borrowing_closure(v);
                }
            }
            Expr::Call { callee, args } => {
                let ctor = matches!(callee.as_ref(), Expr::Ident(n) if matches!(n.as_str(), "Some" | "Ok" | "Err") || n.chars().next().map_or(false, |c| c.is_uppercase()))
                    || matches!(callee.as_ref(), Expr::Path(_));
                if ctor || self.checker.fn_exprs.contains(&(e as *const Expr as usize)) {
                    for a in args {
                        self.forbid_escaping_borrowing_closure(&a.value);
                    }
                }
            }
            Expr::MethodCall { args, .. } => {
                if self.checker.fn_exprs.contains(&(e as *const Expr as usize)) {
                    for a in args {
                        self.forbid_escaping_borrowing_closure(&a.value);
                    }
                }
            }
            _ => {}
        }
    }

    fn forbid_escaping_borrowing_closure_if(&mut self, i: &IfExpr) {
        if let Some(t) = &i.then_block.tail {
            self.forbid_escaping_borrowing_closure(t);
        }
        match &i.else_branch {
            Some(ElseBranch::Block(b)) => {
                if let Some(t) = &b.tail {
                    self.forbid_escaping_borrowing_closure(t);
                }
            }
            Some(ElseBranch::If(inner)) => self.forbid_escaping_borrowing_closure_if(inner),
            None => {}
        }
    }

    fn install_binding(&mut self, name: &str, binding: Binding, new_scope: bool) {
        self.by_ref_closures.remove(name);
        if new_scope {
            self.scopes.last_mut().unwrap().bindings.insert(name.to_string(), binding);
        } else {
            self.lookup_mut_or_insert(name, binding);
        }
    }

    /// Document 6 §5.1's heuristic: if `callee` names a known function
    /// whose signature both takes at least one reference-shaped
    /// parameter and returns a reference-shaped type, the call's
    /// result is conservatively treated as (possibly) borrowing from
    /// every `borrow`/`borrow mut` argument passed at this call site --
    /// approximating Document 6 §5.1's lifetime-elision-driven `'a`
    /// sharing across `x`/`y` in `fn longest<'a>(x: &'a str, y: &'a
    /// str) -> &'a str`.
    fn escaping_borrow_sources(&self, callee: &Expr, args: &[Arg]) -> Vec<String> {
        let Expr::Ident(name) = callee else { return Vec::new() };
        let Some(shape) = self.checker.functions.get(name) else { return Vec::new() };
        if !shape.ret_is_ref {
            return Vec::new();
        }
        args.iter()
            .filter_map(|a| match &a.value {
                Expr::Borrow { expr, .. } => match expr.as_ref() {
                    Expr::Ident(place) => Some(place.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn check_if(&mut self, if_expr: &IfExpr, block: &Block, idx: usize) {
        self.check_expr(&if_expr.cond, block, idx);
        // Document 6 §9.11 (Phase 12 M5 / F1): the `then` block and the `else` part are
        // alternative paths; a move in one does not affect the other.
        let count = if if_expr.else_branch.is_some() { 2 } else { 1 };
        self.branch_join(count, |this, i| {
            if i == 0 {
                this.check_branch(&if_expr.then_block);
                block_diverges(&if_expr.then_block, !this.break_acc.is_empty())
            } else {
                match &if_expr.else_branch {
                    Some(ElseBranch::Block(b)) => {
                        this.check_branch(b);
                        block_diverges(b, !this.break_acc.is_empty())
                    }
                    Some(ElseBranch::If(inner)) => {
                        this.check_if(inner, block, idx);
                        if_diverges(inner, !this.break_acc.is_empty())
                    }
                    None => false,
                }
            }
        });
    }

    fn record_break(&mut self) {
        let st = self.moved_state();
        for slot in self.break_acc.iter_mut() {
            match slot {
                None => *slot = Some(st.clone()),
                Some(acc) => or_state(acc, &st),
            }
        }
    }

    /// A loop body runs more than once, so a variable moved in it (and not given a new value
    /// before the iteration ends) is moved again by the next iteration (Document 6 §9.11).
    /// The body is checked once, then once more from the state at the end of the iteration;
    /// paths that leave through `break`/`return` do not loop back. `cond` is the `while` /
    /// `do-while` condition (`cond_after` puts it after the body).
    fn check_loop(&mut self, cond: Option<&Expr>, body: &Block, cond_after: bool, block: &Block, idx: usize) {
        let base = self.moved_state();
        self.break_acc.push(None);
        let errs_before = self.errors.len();
        self.loop_iteration(cond, body, cond_after, block, idx);
        let raw_end = self.moved_state();
        let carried = if block_diverges_in_loop(body) { base.clone() } else { raw_end.clone() };
        let new_moves = carried.iter().zip(base.iter()).any(|(c, b)| c.iter().any(|(k, m)| *m && !b.get(k).copied().unwrap_or(true)));
        if new_moves {
            self.set_moved_state(&carried);
            let n = self.errors.len();
            self.loop_iteration(cond, body, cond_after, block, idx);
            // the second pass only adds what the first could not see: drop exact repeats
            let known: Vec<String> = self.errors[..n].iter().map(|e| e.message.clone()).collect();
            let mut keep = Vec::new();
            for (i, e) in self.errors.drain(n..).enumerate() {
                let _ = i;
                if !known.contains(&e.message) {
                    keep.push(e);
                }
            }
            self.errors.extend(keep);
        }
        let _ = errs_before;
        let mut after = raw_end;
        if let Some(Some(b)) = self.break_acc.pop() {
            or_state(&mut after, &b);
        }
        let end = self.moved_state();
        or_state(&mut after, &end);
        or_state(&mut after, &base);
        self.set_moved_state(&after);
    }

    fn loop_iteration(&mut self, cond: Option<&Expr>, body: &Block, cond_after: bool, block: &Block, idx: usize) {
        if let (Some(c), false) = (cond, cond_after) {
            self.check_expr(c, block, idx);
        }
        self.check_branch(body);
        if let (Some(c), true) = (cond, cond_after) {
            self.check_expr(c, block, idx);
        }
    }

    /// The "moved" flag of every binding currently in scope, scope by scope.
    fn moved_state(&self) -> Vec<HashMap<String, bool>> {
        self.scopes.iter().map(|s| s.bindings.iter().map(|(k, b)| (k.clone(), b.moved)).collect()).collect()
    }

    fn set_moved_state(&mut self, st: &[HashMap<String, bool>]) {
        for (scope, saved) in self.scopes.iter_mut().zip(st.iter()) {
            for (k, b) in scope.bindings.iter_mut() {
                if let Some(m) = saved.get(k) {
                    b.moved = *m;
                }
            }
        }
    }

    /// Document 6 §9.11: `count` alternative paths (`if`/`else` branches, `match` arms). Each
    /// runs from the move state before the construct; afterwards a binding is moved if it was
    /// moved before or in ANY alternative that does not end in `return` (`run` returns true when
    /// its path diverges). Conservative: it may reject valid code, never accepts a use after a
    /// move on some path.
    fn branch_join<F: FnMut(&mut Self, usize) -> bool>(&mut self, count: usize, mut run: F) {
        let base = self.moved_state();
        let mut joined = base.clone();
        for i in 0..count {
            self.set_moved_state(&base);
            let diverges = run(self, i);
            if !diverges {
                let after = self.moved_state();
                for (j, scope) in after.iter().enumerate() {
                    for (k, m) in scope {
                        if *m {
                            if let Some(slot) = joined.get_mut(j).and_then(|h| h.get_mut(k)) {
                                *slot = true;
                            }
                        }
                    }
                }
            }
        }
        self.set_moved_state(&joined);
    }

    fn check_expr(&mut self, expr: &Expr, block: &Block, idx: usize) {
        match expr {
            Expr::Ident(name) => self.use_ident_expr(expr, name),
            Expr::Literal(_) => {}
            Expr::Path(_) | Expr::TurbofishPath { .. } => {}
            Expr::Paren(e) | Expr::Propagate(e) | Expr::Throw(e)
            | Expr::Unary { expr: e, .. } | Expr::Deref(e) | Expr::Volatile(e) => self.check_expr(e, block, idx),
            // `await e` consumes the future / join handle: awaiting it twice is a use after move
            Expr::Yield(e) | Expr::Await(e) => self.check_moving_operand(e, block, idx),
            Expr::Tuple(items) | Expr::Array(items) => {
                for it in items {
                    self.check_moving_operand(it, block, idx);
                }
                for it in items {
                    self.forbid_escaping_borrowing_closure(it);
                }
            }
            Expr::ArrayRepeat(x, _) => self.check_expr(x, block, idx),
            Expr::StructLit { fields, spread, .. } => {
                for (_, v) in fields {
                    self.check_moving_operand(v, block, idx);
                }
                if let Some(s) = spread {
                    self.check_expr(s, block, idx);
                }
                for (_, v) in fields {
                    self.forbid_escaping_borrowing_closure(v);
                }
            }
            Expr::Binary { lhs, rhs, .. } => {
                self.check_expr(lhs, block, idx);
                self.check_expr(rhs, block, idx);
            }
            Expr::Assign { op, lhs, rhs, .. } => {
                if let Expr::Ident(name) = lhs.as_ref() {
                    if self.is_in_scope(name) {
                        self.check_assign_against_borrows(name);
                        // Both `name = rhs` and every compound form
                        // (`name += rhs`, etc.) mutate `name` -- record
                        // that for Document 10 §4.3's capture-mode
                        // inference regardless of which form this is.
                        self.record_capture_if_outer(name, true);
                        if matches!(op, AssignOp::Eq) {
                            // Plain assignment fully replaces the
                            // binding's value -- reclassify from `rhs`,
                            // same as a `let` initializer.
                            self.declare_binding(name, rhs, block, idx, /* new_scope */ false);
                        } else {
                            // Compound assignment (`+=`, `-=`, etc.) is
                            // a read-modify-write of `name`'s CURRENT
                            // value using `rhs` -- `name` keeps its own
                            // existing binding state (is_copy,
                            // borrow_sources); it is not reclassified
                            // from `rhs`'s shape at all (a real,
                            // previously-latent bug caught while
                            // implementing Phase 7's mutation-capture
                            // tracking: naively routing every `Assign`
                            // through `declare_binding` regardless of
                            // `op` would have discarded `name`'s real
                            // state and adopted `rhs`'s instead -- e.g.
                            // `total += x` would have silently made
                            // `total`'s is_copy/borrow_sources become
                            // `x`'s, which is simply wrong for a
                            // compound update; not exercised by any
                            // Phase 6 test, since none used compound
                            // assignment, but fixed here at the root
                            // rather than only for the closure case
                            // that surfaced it). Still checked for
                            // move-validity (via `use_ident`) and its
                            // `rhs` is still fully walked.
                            self.use_ident(name);
                            self.check_expr(rhs, block, idx);
                        }
                        return;
                    }
                }
                self.check_expr(rhs, block, idx);
                self.check_expr(lhs, block, idx);
            }
            Expr::Cast { expr: e, .. } => self.check_expr(e, block, idx),
            Expr::Range { lo, hi, .. } => {
                self.check_expr(lo, block, idx);
                self.check_expr(hi, block, idx);
            }
            Expr::Field { expr: e, .. } => self.check_expr(e, block, idx),
            Expr::Index { expr: e, index } => {
                self.check_expr(e, block, idx);
                self.check_expr(index, block, idx);
            }
            Expr::Call { callee, args } => {
                self.check_expr(callee, block, idx);
                self.check_call_args(args, block, idx);
                self.forbid_escaping_borrowing_closure(expr);
                self.check_js_closure_args(callee, args);
                if let Expr::Path(segs) = callee.as_ref() {
                    if segs.len() == 2 && segs[0] == "thread" && segs[1] == "spawnOS" {
                        if let Some(a) = args.first() {
                            self.check_task_closure(&a.value, "thread::spawnOS");
                        }
                    }
                }
            }
            Expr::MethodCall { receiver, args, .. } => {
                if self.checker.join_receivers.contains(&(receiver.as_ref() as *const Expr as usize)) {
                    // `JoinHandle::join` consumes the handle: a second `join` is a use after move
                    self.check_moving_operand(receiver, block, idx);
                } else {
                    self.check_expr(receiver, block, idx);
                }
                self.check_call_args(args, block, idx);
                // a guard made inside this statement (a `match m.tryLock()` scrutinee, a temporary) is tied to
                // its lock for the whole statement
                if let Some(root) = guard_root(&self.checker.guard_exprs, expr) {
                    self.record_borrow(&root, "a lock guard", idx);
                }
                self.forbid_escaping_borrowing_closure(expr);
            }
            Expr::Borrow { mutable, expr: inner } => {
                // A bare `borrow x` / `borrow mut x` appearing OUTSIDE
                // a call-argument position (e.g. `let r = borrow x;`,
                // already handled for the `let`/assign case by
                // `classify_initializer`, but this arm also covers
                // uses inside larger expressions) -- registers a
                // temporary, same-statement-lifetime borrow so
                // conflicts are still caught even when not bound to a
                // name.
                if let Expr::Ident(place) = inner.as_ref() {
                    self.register_borrow(place, *mutable, "<temporary>", idx, idx);
                } else {
                    self.check_expr(inner, block, idx);
                }
            }
            Expr::Return(inner) => {
                if let Some(e) = inner {
                    self.check_return_value(e, block, idx);
                }
            }
            Expr::If(if_expr) => self.check_if(if_expr, block, idx),
            Expr::Match(m) => {
                self.check_expr(&m.scrutinee, block, idx);
                self.branch_join(m.arms.len(), |this, i| {
                    let arm = &m.arms[i];
                    if let Some(g) = &arm.guard {
                        this.check_expr(g, block, idx);
                    }
                    match &arm.body {
                        MatchArmBody::Expr(e) => {
                            this.check_branch_expr(e);
                            expr_diverges(e, !this.break_acc.is_empty())
                        }
                        MatchArmBody::Block(b) => {
                            this.check_branch(b);
                            block_diverges(b, !this.break_acc.is_empty())
                        }
                    }
                });
            }
            Expr::Loop(l) => match l.as_ref() {
                LoopExpr::Loop { body, .. } => self.check_loop(None, body, false, block, idx),
                LoopExpr::While { cond, body, .. } => self.check_loop(Some(cond), body, false, block, idx),
                LoopExpr::For { iter, body, .. } => {
                    // `for x in g` consumes a generator variable (it is moved into the loop)
                    self.check_moving_operand(iter, block, idx);
                    self.check_loop(None, body, false, block, idx);
                }
                LoopExpr::DoWhile { body, cond } => self.check_loop(Some(cond), body, true, block, idx),
            },
            Expr::Block(b) => self.check_branch(b),
            Expr::Unsafe(b) => self.check_branch(b),
            Expr::Closure(c) => {
                // Phase 7 (Document 10 §4.3): an unbound closure
                // literal -- one not directly bound via `let`/`=`, e.g.
                // passed straight into `.map(|x| ...)` -- still gets
                // full capture-mode analysis via the same machinery as
                // a named one, just with `named_as: None`, so its
                // non-move captures are temporary borrows lasting only
                // this statement (Document 6 §3's `printName(borrow
                // alice)` temporary-borrow shape) rather than
                // persistent ones tied to a binding's own last-use.
                let (captures, moved) = self.walk_closure_body_for_captures(c);
                self.apply_closure_captures(expr as *const Expr as usize, c, captures, moved, None, block, idx);
            }
            Expr::TryCatch { try_block, catch_block, .. } => {
                self.check_branch(try_block);
                self.check_branch(catch_block);
            }
            Expr::Styled { expr: e, props } => {
                self.check_expr(e, block, idx);
                for (_, v) in props {
                    self.check_expr(v, block, idx);
                }
            }
            Expr::Layout { expr: e, props, children } => {
                self.check_expr(e, block, idx);
                for (_, v) in props {
                    self.check_expr(v, block, idx);
                }
                for c in children {
                    self.check_expr(c, block, idx);
                }
            }
            Expr::ComponentChildren { children, .. } => {
                for c in children {
                    self.check_expr(c, block, idx);
                }
            }
            Expr::EventHandler { body, .. } => self.check_expr(body, block, idx),
            // Domain-specific constructs whose full semantics belong to
            // later phases (spawn/select/query — Phase 12/18/20); still
            // safe to leave unchecked here since Phase 6's exit
            // criteria (Document 6 §8) never exercises them.
            Expr::Spawn(inner) => {
                // `spawn f` of a future held in a variable consumes it
                if matches!(inner.as_ref(), Expr::Closure(_)) {
                    self.check_expr(inner, block, idx);
                } else {
                    self.check_moving_operand(inner, block, idx);
                }
                self.check_task_closure(inner, "spawn");
            }
            Expr::Select(arms) => {
                // each arm only BORROWS its receiver (a read, never a move); the arm binds an `Option<T>`
                for a in arms {
                    self.check_expr(&a.channel_expr, block, idx);
                }
                self.branch_join(arms.len(), |this, i| {
                    let arm = &arms[i];
                    let copy = this.checker.tuple_copy.get(&(&arm.channel_expr as *const Expr as usize)).and_then(|v| v.first().copied());
                    this.scopes.push(Scope::default());
                    this.declare_pattern_bindings(&arm.pattern, copy, None);
                    this.check_branch_expr(&arm.body);
                    this.scopes.pop();
                    expr_diverges(&arm.body, !this.break_acc.is_empty())
                });
            }
            Expr::Query(_) => {}
        }
    }

    /// Register 204: a closure given to an `import "js"` function may be kept by JavaScript and called later, so it
    /// follows the escape rule of `spawn`: it captures nothing, or it is a `move` closure, or it is a named function.
    fn check_js_closure_args(&mut self, callee: &Expr, args: &[Arg]) {
        let name = match callee {
            Expr::Ident(n) => n.clone(),
            Expr::Path(segs) => match segs.last() {
                Some(n) => n.clone(),
                None => return,
            },
            _ => return,
        };
        let Some(idx) = self.checker.js_fn_params.get(&name).cloned() else { return };
        for i in idx {
            if let Some(a) = args.get(i) {
                self.check_js_closure(&a.value);
            }
        }
    }

    fn check_js_closure(&mut self, e: &Expr) {
        let bad = |this: &mut Self, n: &str| {
            this.err(format!(
                "a closure given to a JavaScript function may be kept and called later, so it cannot borrow `{}` from this function: capture it with `move` (Document 21 §9.12 item 7)",
                n
            ));
        };
        match e {
            Expr::Paren(i) => self.check_js_closure(i),
            Expr::Closure(_) => {
                let Some(info) = self.closure_info.get(&(e as *const Expr as usize)).cloned() else { return };
                for (n, mode) in &info.captures {
                    if !matches!(mode, CapMode::Move) || self.ref_params.contains(n) {
                        bad(self, n);
                        return;
                    }
                }
            }
            Expr::Ident(n) => {
                if self.by_ref_closures.contains(n.as_str()) {
                    let src = self.lookup(n).and_then(|b| b.borrow_sources.first().cloned()).unwrap_or_else(|| n.clone());
                    bad(self, &src);
                }
            }
            _ => {}
        }
    }

    /// A closure handed to `spawn` / `thread::spawnOS` becomes a task that may outlive the frame it
    /// was written in (Doc 10 §4.3, Doc 12 §11.7): it may not borrow a local of that frame.
    fn check_task_closure(&mut self, inner: &Expr, what: &str) {
        let Expr::Closure(_) = inner else { return };
        let key = inner as *const Expr as usize;
        let Some(info) = self.closure_info.get(&key).cloned() else { return };
        for (name, mode) in &info.captures {
            if !matches!(mode, CapMode::Move) {
                self.err(format!(
                    "this task may outlive `{}`: the closure given to `{}` borrows the local `{}`; write `move` (the task then owns its own copy or the moved value)",
                    name, what, name
                ));
            }
        }
    }

    /// `return x;` moves `x` out of the function (Document 6 §4.1/§9.8): rejected when a borrow
    /// of `x` is still used after this statement. The binding is not marked moved (the
    /// function ends; a flow-insensitive mark would reject `if c { return x; } use(x)`).
    fn check_return_value(&mut self, e: &Expr, block: &Block, idx: usize) {
        if let Expr::Ident(name) = e {
            self.use_ident(name);
            self.note_closure_move_of(e);
            self.forbid_escaping_borrowing_closure(e);
            let is_copy = self.lookup(name).map(|b| b.is_copy).unwrap_or(true);
            let outer_closure = self
                .capture_stack
                .last()
                .map_or(false, |f| self.lookup_scope_idx(name).map_or(false, |i| i < f.boundary_depth));
            if !is_copy && !outer_closure {
                self.check_move_against_borrows(name, true);
            }
            return;
        }
        self.check_expr(e, block, idx);
        self.forbid_escaping_borrowing_closure(e);
    }

    fn lookup_mut_or_insert(&mut self, name: &str, binding: Binding) {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(slot) = scope.bindings.get_mut(name) {
                *slot = binding;
                return;
            }
        }
    }

    /// An operand that is stored by value (struct field, tuple/array element): a bare non-`Copy`
    /// identifier is moved into the new value (Document 6 §4.1) -- the same rule as a call
    /// argument. (Phase 12 M1 follow-up: this was missing, so `let w = W { c: c }; use(c)` was
    /// accepted and read a zeroed value.)
    fn check_moving_operand(&mut self, e: &Expr, block: &Block, idx: usize) {
        if let Expr::Ident(name) = e {
            self.use_ident_expr(e, name);
            let is_copy = self.lookup(name).map(|b| b.is_copy).unwrap_or(true);
            if !is_copy {
                self.mark_moved(name);
            }
        } else {
            self.check_expr(e, block, idx);
        }
    }

    fn check_call_args(&mut self, args: &[Arg], block: &Block, idx: usize) {
        for arg in args {
            match &arg.value {
                Expr::Borrow { mutable, expr: inner } if matches!(inner.as_ref(), Expr::Ident(_)) => {
                    if let Expr::Ident(place) = inner.as_ref() {
                        // First check the underlying place hasn't
                        // itself been moved (borrowing a moved value is
                        // just as invalid as reading it).
                        self.use_ident(place);
                        self.register_borrow(place, *mutable, "<temporary>", idx, idx);
                    }
                }
                Expr::Ident(name) => {
                    self.use_ident_expr(&arg.value, name);
                    // A bare by-value identifier argument: moves the
                    // argument per Document 6 §4.1's `consume(alice)`
                    // example, UNLESS the callee's corresponding
                    // parameter is `borrow`/`borrow mut` (already
                    // handled by the `Expr::Borrow` arm above when the
                    // caller writes it explicitly) or the argument's
                    // own type is Copy.
                    let is_copy = self.lookup(name).map(|b| b.is_copy).unwrap_or(true);
                    if !is_copy {
                        self.mark_moved(name);
                    }
                }
                other => self.check_expr(other, block, idx),
            }
        }
    }

    /// Checks a nested block as an independent branch: its own moves
    /// and borrows are still validated internally, but (per the module
    /// doc's "Branches are checked, not merged" note) don't propagate
    /// to sibling branches or to code after the construct. Implemented
    /// by simply running the ordinary block-checking logic and letting
    /// its scope push/pop naturally discard whatever it introduced;
    /// the one thing that DOES persist across branches on purpose is
    /// `moved` flags on OUTER bindings (found via `lookup_mut`, which
    /// searches all open scopes) — conservatively carrying a possible
    /// move forward is the safe direction (see module doc).
    fn check_branch(&mut self, block: &Block) {
        self.check_block(block);
    }

    /// Checks a lone expression as its own block. The expression is checked in place (never
    /// cloned): closure information is keyed by the address of the AST node (Phase 12 M1).
    fn check_branch_expr(&mut self, expr: &Expr) {
        let empty_block = Block { stmts: Vec::new(), tail: None };
        self.scopes.push(Scope::default());
        let serial = self.next_serial;
        self.next_serial += 1;
        self.block_stack.push((serial, 0));
        self.check_expr(expr, &empty_block, 0);
        self.block_stack.pop();
        self.scopes.pop();
    }
}

/// Computes the strict-NLL last-use index for a borrow-holding
/// binding `name`, declared at statement `decl_idx` of `block`. Per
/// Document 6 §3.1's corrected note (a never-read borrow expires
/// immediately at its own creation point, not conservatively at block
/// end) and §3.2, a borrow is live from creation through its last
/// actual textual read -- and if it has no later read anywhere in the
/// block (including the tail), its live range is just its own
/// creation point, i.e. it's already dead by the very next statement.
/// Returns `decl_idx` itself in that "never read again" case (so
/// `expire_place`'s `last < at_idx` check removes it as soon as
/// anything else touches the same place at any later statement);
/// returns `block.stmts.len()` (a sentinel one-past-the-end) when the
/// *tail* expression reads it, since the tail is textually last;
/// otherwise returns the index of the latest statement (strictly
/// after `decl_idx`) that reads `name` -- which may be BEFORE or AFTER
/// any other statement index being checked against, since this is a
/// full forward scan of the whole block computed once, not merely "was
/// it read before this point" (this is what correctly reproduces
/// Document 6 §3.1's corrected example, where `ref2` is read only in
/// the block's LAST statement, *after* `ref3` is created, and must
/// still be treated as live at `ref3`'s creation point).
fn compute_last_use(block: &Block, decl_idx: usize, name: &str) -> usize {
    let mut last_stmt_use: Option<usize> = None;
    for (j, stmt) in block.stmts.iter().enumerate() {
        if j <= decl_idx {
            continue;
        }
        if stmt_reads_ident(stmt, name) {
            last_stmt_use = Some(j);
        }
    }
    let tail_reads = block.tail.as_ref().map_or(false, |t| expr_reads_ident(t, name));
    if tail_reads {
        block.stmts.len()
    } else if let Some(j) = last_stmt_use {
        j
    } else {
        decl_idx
    }
}

fn stmt_reads_ident(stmt: &Stmt, name: &str) -> bool {
    match stmt {
        Stmt::Let { value, .. } => value.as_ref().map_or(false, |v| expr_reads_ident(v, name)),
        Stmt::Expr(e) | Stmt::Yield(e) => expr_reads_ident(e, name),
        Stmt::Return(Some(e)) => expr_reads_ident(e, name),
        Stmt::Return(None) | Stmt::Break { value: None, .. } | Stmt::Continue { .. } | Stmt::Item(_) => false,
        Stmt::Break { value: Some(e), .. } => expr_reads_ident(e, name),
        Stmt::TargetBlock(_, b) => block_reads_ident(b, name),
    }
}

fn block_reads_ident(block: &Block, name: &str) -> bool {
    block.stmts.iter().any(|s| stmt_reads_ident(s, name))
        || block.tail.as_ref().map_or(false, |t| expr_reads_ident(t, name))
}

/// Recursively checks whether `Expr::Ident(name)` appears anywhere
/// within `expr`, at any depth (including inside nested blocks,
/// closures, if/match/loop bodies). Used only to find evidence a
/// borrow-holding binding is read again later, per
/// `compute_last_use`'s strict-NLL "not found anywhere -> dead
/// immediately" rule (see the module doc's "Strict NLL, not a
/// conservative approximation" note) -- which means, UNLIKE under the
/// old conservative-fallback design this pass used to have,
/// under-coverage here is no longer merely a precision cost: a genuine
/// later read that this walker fails to find would make a still-live
/// borrow look dead, which could let a real aliasing violation through
/// undetected. This walker is written to cover every `Expr` variant
/// that can syntactically contain a sub-expression, EXCEPT `Spawn`/
/// `Select`/`Query` (Document 3 Category D/I, Document 20) — their
/// internal syntax isn't otherwise analyzed anywhere in this pass
/// either (deferred to Phases 12/18/20 per Document 25, same as
/// `check_expr`'s own no-op treatment of them) and no Document 6 §8
/// case exercises them, but rather than silently return `false` (which
/// would now be a real soundness gap: a `spawn { print(ref1); }`
/// between a borrow's creation and a later conflicting borrow would be
/// invisible to this walker), they conservatively return `true` --
/// "assume it might read anything" -- so a borrow followed by one of
/// these constructs is never incorrectly treated as dead. This trades
/// a small amount of precision (an unrelated `spawn`/`select`/`query`
/// block downstream can make a borrow look longer-lived than it really
/// is) for soundness, which is the only acceptable trade in this
/// direction, until those constructs get real semantic analysis.
fn expr_reads_ident(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Ident(n) => n == name,
        Expr::Literal(_) | Expr::Path(_) | Expr::TurbofishPath { .. } => false,
        Expr::Paren(e) | Expr::Await(e) | Expr::Propagate(e) | Expr::Throw(e)
        | Expr::Unary { expr: e, .. } | Expr::Yield(e) | Expr::Field { expr: e, .. }
        | Expr::Cast { expr: e, .. } | Expr::Borrow { expr: e, .. } | Expr::Deref(e) | Expr::Volatile(e) => expr_reads_ident(e, name),
        Expr::Tuple(items) | Expr::Array(items) => items.iter().any(|e| expr_reads_ident(e, name)),
        Expr::ArrayRepeat(x, n) => expr_reads_ident(x, name) || expr_reads_ident(n, name),
        Expr::StructLit { fields, spread, .. } => {
            fields.iter().any(|(_, v)| expr_reads_ident(v, name))
                || spread.as_ref().map_or(false, |s| expr_reads_ident(s, name))
        }
        Expr::Binary { lhs, rhs, .. } | Expr::Range { lo: lhs, hi: rhs, .. } => {
            expr_reads_ident(lhs, name) || expr_reads_ident(rhs, name)
        }
        Expr::Assign { lhs, rhs, .. } => expr_reads_ident(lhs, name) || expr_reads_ident(rhs, name),
        Expr::Index { expr: e, index } => expr_reads_ident(e, name) || expr_reads_ident(index, name),
        Expr::Call { callee, args } => {
            expr_reads_ident(callee, name) || args.iter().any(|a| expr_reads_ident(&a.value, name))
        }
        Expr::MethodCall { receiver, args, .. } => {
            expr_reads_ident(receiver, name) || args.iter().any(|a| expr_reads_ident(&a.value, name))
        }
        Expr::Return(inner) => inner.as_ref().map_or(false, |e| expr_reads_ident(e, name)),
        Expr::If(if_expr) => {
            expr_reads_ident(&if_expr.cond, name)
                || block_reads_ident(&if_expr.then_block, name)
                || match &if_expr.else_branch {
                    Some(ElseBranch::Block(b)) => block_reads_ident(b, name),
                    Some(ElseBranch::If(inner)) => expr_reads_ident(&Expr::If(inner.clone()), name),
                    None => false,
                }
        }
        Expr::Match(m) => {
            expr_reads_ident(&m.scrutinee, name)
                || m.arms.iter().any(|arm| {
                    arm.guard.as_ref().map_or(false, |g| expr_reads_ident(g, name))
                        || match &arm.body {
                            MatchArmBody::Expr(e) => expr_reads_ident(e, name),
                            MatchArmBody::Block(b) => block_reads_ident(b, name),
                        }
                })
        }
        Expr::Loop(l) => match l.as_ref() {
            LoopExpr::Loop { body, .. } => block_reads_ident(body, name),
            LoopExpr::While { cond, body, .. } => expr_reads_ident(cond, name) || block_reads_ident(body, name),
            LoopExpr::For { iter, body, .. } => expr_reads_ident(iter, name) || block_reads_ident(body, name),
            LoopExpr::DoWhile { body, cond } => block_reads_ident(body, name) || expr_reads_ident(cond, name),
        },
        Expr::Block(b) | Expr::Unsafe(b) => block_reads_ident(b, name),
        Expr::Closure(c) => match &c.body {
            ClosureBody::Expr(e) => expr_reads_ident(e, name),
            ClosureBody::Block(b) => block_reads_ident(b, name),
        },
        Expr::TryCatch { try_block, catch_block, .. } => {
            block_reads_ident(try_block, name) || block_reads_ident(catch_block, name)
        }
        Expr::Styled { expr: e, props } => {
            expr_reads_ident(e, name) || props.iter().any(|(_, v)| expr_reads_ident(v, name))
        }
        Expr::Layout { expr: e, props, children } => {
            expr_reads_ident(e, name)
                || props.iter().any(|(_, v)| expr_reads_ident(v, name))
                || children.iter().any(|c| expr_reads_ident(c, name))
        }
        Expr::ComponentChildren { children, .. } => children.iter().any(|c| expr_reads_ident(c, name)),
        Expr::EventHandler { body, .. } => expr_reads_ident(body, name),
        // Conservatively "might read anything" -- see this function's
        // doc comment above for why `false` here would now be a real
        // soundness gap rather than merely a precision cost.
        Expr::Spawn(inner) => expr_reads_ident(inner, name),
        Expr::Select(_) | Expr::Query(_) => true,
    }
}

fn binding_name(pattern: &Pattern) -> Option<String> {
    match pattern {
        Pattern::Ident(n) | Pattern::Mut(n) => Some(n.clone()),
        // Destructuring patterns (tuple/array/tuple-struct/or) aren't
        // tracked -- same, already-established limitation `types.rs`
        // itself documents for `Stmt::Let` (Phase 3's own comment:
        // "bindings introduced by a destructuring `let` simply aren't
        // added to `env` yet... a safe failure mode, not a silent
        // wrong answer"). Mirrored here for consistency: such bindings
        // are simply never borrow-tracked (no false errors, but also
        // no move/borrow protection for them yet — a known, shared gap
        // rather than a new one introduced by this pass).
        _ => None,
    }
}

/// True when every path through the block ends in `return` — or, with `brk`, also in `break`
/// (inside a loop the moves at a `break` are recorded separately and do not loop back).
fn block_diverges(b: &Block, brk: bool) -> bool {
    let ends = |s: &Stmt| matches!(s, Stmt::Return(_)) || (brk && matches!(s, Stmt::Break { .. }));
    if b.stmts.iter().any(|s| ends(s)) {
        return true;
    }
    if let Some(Stmt::Expr(e)) = b.stmts.last() {
        if expr_diverges(e, brk) {
            return true;
        }
    }
    b.tail.as_ref().map_or(false, |t| expr_diverges(t, brk))
}

fn expr_diverges(e: &Expr, brk: bool) -> bool {
    match e {
        Expr::Return(_) => true,
        Expr::Paren(i) => expr_diverges(i, brk),
        Expr::Block(b) => block_diverges(b, brk),
        Expr::If(i) => if_diverges(i, brk),
        _ => false,
    }
}

fn if_diverges(i: &IfExpr, brk: bool) -> bool {
    block_diverges(&i.then_block, brk)
        && match &i.else_branch {
            Some(ElseBranch::Block(b)) => block_diverges(b, brk),
            Some(ElseBranch::If(inner)) => if_diverges(inner, brk),
            None => false,
        }
}

fn or_state(acc: &mut Vec<HashMap<String, bool>>, other: &[HashMap<String, bool>]) {
    for (j, scope) in other.iter().enumerate() {
        for (k, m) in scope {
            if *m {
                if let Some(slot) = acc.get_mut(j).and_then(|h| h.get_mut(k)) {
                    *slot = true;
                }
            }
        }
    }
}

/// Like `block_diverges` but a `break` also ends the path (it never reaches the next iteration).
fn block_diverges_in_loop(b: &Block) -> bool {
    block_diverges(b, true)
}

/// If `e` is a call that returns a lock guard (`m.lock()`, `s.m.tryRead()`, ..), the root variable of its
/// receiver. A guard points INTO its lock and releases it when dropped (at the end of its scope), so
/// the lock's variable may not be moved or reassigned while the guard can still be alive (Document 14 §9.5;
/// a moved lock leaves a zeroed slot behind, and the guard would release the wrong lock).
pub(crate) fn guard_root(guards: &std::collections::HashSet<usize>, e: &Expr) -> Option<String> {
    let mut e = e;
    while let Expr::Paren(i) = e {
        e = i;
    }
    let Expr::MethodCall { receiver, .. } = e else { return None };
    if !guards.contains(&(e as *const Expr as usize)) {
        return None;
    }
    let mut r: &Expr = receiver;
    loop {
        match r {
            Expr::Paren(i) | Expr::Deref(i) => r = i,
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => r = expr,
            Expr::Borrow { expr, .. } => r = expr,
            _ => break,
        }
    }
    match r {
        Expr::Ident(n) => Some(n.clone()),
        _ => None,
    }
}
