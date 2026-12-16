//! `#target(native|wasm|all) { .. }` (Document 2 §8, Document 21 §9.2 and §9.14).
//!
//! The parser keeps the blocks as they were written. This pass runs right after parsing and **before name
//! resolution**: a block of the other target is dropped (it is parsed but never type-checked, never named), a block of
//! the build's target is spliced into the enclosing item list or statement list, so that its items belong to the
//! enclosing module and its statements to the enclosing block, with no new scope (§9.14).
//!
//! Two rules need the position of a declaration, which is lost after splicing, so they are checked here:
//! * `import "js"` may only stand directly inside a `#target(wasm)` block (§9.5a);
//! * item-level `#target` blocks do not nest in each other (§9.2).

use crate::ast::*;
use crate::desugar::{block_children_mut, expr_children_mut, ChildMut};
use std::collections::BTreeMap;

/// The compilation target of a build (`--target`, Document 21 §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Native,
    Wasm,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Target::Native => "native",
            Target::Wasm => "wasm",
        }
    }
}

fn active(kind: TargetKind, t: Target) -> bool {
    match kind {
        TargetKind::All => true,
        TargetKind::Native => t == Target::Native,
        TargetKind::Wasm => t == Target::Wasm,
    }
}

const NOT_IN_WASM_BLOCK: &str = "`import \"js\"` only exists for the wasm target: put it inside a `#target(wasm)` block (Document 21 §9.5a)";

struct Ctx {
    target: Target,
    /// directly inside a `#target(wasm)` block (not through `#target(all)` or a nested module)
    in_wasm: bool,
    in_block: bool,
    errors: Vec<String>,
    /// names bound or declared inside dropped blocks -> the target they exist for ("wasm" / "native"); used to say
    /// "it is defined only under `#target(wasm)`" when such a name is used (Document 21 §9.14 rule 3)
    dropped: BTreeMap<String, String>,
}

/// Filters the items of one file or module. Returns the items to keep; errors are appended to `errors`.
pub fn filter_items(items: Vec<Item>, target: Target, errors: &mut Vec<String>, dropped: &mut BTreeMap<String, String>) -> Vec<Item> {
    let mut cx = Ctx { target, in_wasm: false, in_block: false, errors: Vec::new(), dropped: BTreeMap::new() };
    let out = items_in(items, &mut cx);
    errors.append(&mut cx.errors);
    for (k, v) in cx.dropped {
        dropped.entry(k).or_insert(v);
    }
    out
}

fn kind_name(k: TargetKind) -> Option<&'static str> {
    match k {
        TargetKind::Native => Some("native"),
        TargetKind::Wasm => Some("wasm"),
        TargetKind::All => None,
    }
}

fn pattern_names(p: &Pattern, out: &mut Vec<String>) {
    match p {
        Pattern::Ident(n) | Pattern::Mut(n) => out.push(n.clone()),
        Pattern::TupleStruct(_, v) | Pattern::Tuple(v) | Pattern::Or(v) => v.iter().for_each(|x| pattern_names(x, out)),
        Pattern::Array(v, rest) => {
            v.iter().for_each(|x| pattern_names(x, out));
            if let Some(Some(n)) = rest {
                out.push(n.clone());
            }
        }
        _ => {}
    }
}

fn item_name(it: &Item) -> Option<String> {
    Some(match &it.kind {
        ItemKind::Fn(f) => f.name.clone(),
        ItemKind::Struct(x) => x.name.clone(),
        ItemKind::Enum(x) => x.name.clone(),
        ItemKind::Trait(x) => x.name.clone(),
        ItemKind::Const(x) => x.name.clone(),
        ItemKind::Static(x) => x.name.clone(),
        ItemKind::TypeAlias(x) => x.name.clone(),
        ItemKind::Mod(x) => x.name.clone(),
        _ => return None,
    })
}

/// Remembers what a dropped statement block would have defined.
fn note_dropped_stmts(b: &Block, tn: &str, cx: &mut Ctx) {
    for s in &b.stmts {
        match s {
            Stmt::Let { pattern, .. } => {
                let mut v = Vec::new();
                pattern_names(pattern, &mut v);
                for n in v {
                    cx.dropped.entry(n).or_insert_with(|| tn.to_string());
                }
            }
            Stmt::Item(it) => {
                if let Some(n) = item_name(it) {
                    cx.dropped.entry(n).or_insert_with(|| tn.to_string());
                }
            }
            Stmt::TargetBlock(_, inner) => note_dropped_stmts(inner, tn, cx),
            _ => {}
        }
    }
}

fn note_dropped_items(items: &[Item], tn: &str, cx: &mut Ctx) {
    for it in items {
        if let ItemKind::TargetBlock(_, inner) = &it.kind {
            note_dropped_items(inner, tn, cx);
        } else if let Some(n) = item_name(it) {
            cx.dropped.entry(n).or_insert_with(|| tn.to_string());
        }
    }
}

fn items_in(items: Vec<Item>, cx: &mut Ctx) -> Vec<Item> {
    let mut out = Vec::new();
    for mut it in items {
        if matches!(it.kind, ItemKind::TargetBlock(..)) {
            let ItemKind::TargetBlock(kind, inner) = std::mem::replace(&mut it.kind, ItemKind::TargetBlock(TargetKind::All, Vec::new())) else { unreachable!() };
            if cx.in_block {
                cx.errors.push(format!(
                    "error: `#target` blocks do not nest at module level (Document 21 §9.2); remove the inner block --> {}",
                    it.span
                ));
            }
            if active(kind, cx.target) {
                let (was_wasm, was_block) = (cx.in_wasm, cx.in_block);
                cx.in_wasm = kind == TargetKind::Wasm;
                cx.in_block = true;
                out.extend(items_in(inner, cx));
                cx.in_wasm = was_wasm;
                cx.in_block = was_block;
            } else {
                // dropped: still look for the one rule that holds whatever the target is
                let (was_wasm, was_block) = (cx.in_wasm, cx.in_block);
                cx.in_wasm = kind == TargetKind::Wasm;
                cx.in_block = true;
                check_dropped(&inner, cx);
                if let Some(tn) = kind_name(kind) {
                    note_dropped_items(&inner, tn, cx);
                }
                cx.in_wasm = was_wasm;
                cx.in_block = was_block;
            }
            continue;
        }
        item_bodies(&mut it, cx);
        out.push(it);
    }
    out
}

/// `import "js"` position rule inside a dropped block (the block is not otherwise looked at).
fn check_dropped(items: &[Item], cx: &mut Ctx) {
    for it in items {
        match &it.kind {
            ItemKind::Fn(f) if f.js_import.is_some() && !cx.in_wasm => cx.errors.push(format!("error: {} --> {}", NOT_IN_WASM_BLOCK, it.span)),
            ItemKind::TargetBlock(kind, inner) => {
                let was = cx.in_wasm;
                cx.in_wasm = *kind == TargetKind::Wasm;
                check_dropped(inner, cx);
                cx.in_wasm = was;
            }
            ItemKind::Mod(m) => {
                let was = (cx.in_wasm, cx.in_block);
                cx.in_wasm = false;
                cx.in_block = false;
                check_dropped(&m.items, cx);
                cx.in_wasm = was.0;
                cx.in_block = was.1;
            }
            _ => {}
        }
    }
}

fn item_bodies(it: &mut Item, cx: &mut Ctx) {
    let span = it.span;
    match &mut it.kind {
        ItemKind::Fn(f) => {
            if f.js_import.is_some() && !cx.in_wasm {
                cx.errors.push(format!("error: {} --> {}", NOT_IN_WASM_BLOCK, span));
            }
            if let Some(b) = &mut f.body {
                block(b, cx);
            }
        }
        ItemKind::Impl(im) => {
            for i in im.items.iter_mut() {
                if let ImplItem::Fn(f) = i {
                    if let Some(b) = &mut f.body {
                        block(b, cx);
                    }
                }
            }
        }
        ItemKind::Trait(t) => {
            for i in t.items.iter_mut() {
                if let TraitItem::Fn(f) = i {
                    if let Some(b) = &mut f.body {
                        block(b, cx);
                    }
                }
            }
        }
        ItemKind::Actor(a) => {
            for i in a.items.iter_mut() {
                if let ActorItem::On(h) = i {
                    block(&mut h.body, cx);
                }
            }
        }
        ItemKind::Mod(m) => {
            // a nested module is a new item list: blocks of the outer file do not make it "inside" one
            let was = (cx.in_wasm, cx.in_block);
            cx.in_wasm = false;
            cx.in_block = false;
            let inner = std::mem::take(&mut m.items);
            m.items = items_in(inner, cx);
            cx.in_wasm = was.0;
            cx.in_block = was.1;
        }
        _ => {}
    }
}

fn block(b: &mut Block, cx: &mut Ctx) {
    // splice the statements of active blocks (recursively, since the inner ones may hold blocks too)
    let stmts = std::mem::take(&mut b.stmts);
    let mut out = Vec::with_capacity(stmts.len());
    for s in stmts {
        match s {
            Stmt::TargetBlock(kind, mut blk) => {
                if active(kind, cx.target) {
                    block(&mut blk, cx);
                    out.extend(blk.stmts);
                } else if let Some(tn) = kind_name(kind) {
                    note_dropped_stmts(&blk, tn, cx);
                }
            }
            other => out.push(other),
        }
    }
    b.stmts = out;
    for s in b.stmts.iter_mut() {
        if let Stmt::Item(it) = s {
            let was = (cx.in_wasm, cx.in_block);
            cx.in_wasm = false;
            cx.in_block = false;
            item_bodies(it, cx);
            cx.in_wasm = was.0;
            cx.in_block = was.1;
        }
    }
    for c in block_children_mut(b) {
        match c {
            ChildMut::E(e) => expr(e, cx),
            ChildMut::B(inner) => block(inner, cx),
        }
    }
}

fn expr(e: &mut Expr, cx: &mut Ctx) {
    for c in expr_children_mut(e) {
        match c {
            ChildMut::E(x) => expr(x, cx),
            ChildMut::B(b) => block(b, cx),
        }
    }
}
