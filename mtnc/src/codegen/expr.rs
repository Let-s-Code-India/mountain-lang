//! Statements, expressions, patterns and control flow for `codegen.rs`.

use super::*;
use inkwell::values::{AsValueRef, BasicValue};

/// A folded constant scalar (Phase 11b-1).
#[derive(Clone, Copy, Debug)]
pub(super) enum ConstVal {
    I(i128),
    F(f64),
    B(bool),
}

enum SwKind {
    Const(u64),
    CatchAll,
}

fn flatten_patterns(ps: &[Pattern]) -> Vec<&Pattern> {
    let mut out = Vec::new();
    for p in ps {
        match p {
            Pattern::Or(alts) => out.extend(flatten_patterns(alts)),
            other => out.push(other),
        }
    }
    out
}

fn pattern_binds(p: &Pattern) -> bool {
    match p {
        Pattern::Mut(_) => true,
        Pattern::Ident(n) => !n.contains("::"), // refined by callers that know the type
        Pattern::Tuple(s) | Pattern::TupleStruct(_, s) | Pattern::Or(s) => s.iter().any(pattern_binds),
        _ => false,
    }
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    // ------------------------------------------------------------------
    // Blocks and statements
    // ------------------------------------------------------------------

    pub(super) fn gen_block(&mut self, b: &Block) -> R<(V<'ctx>, Ty)> {
        self.push_scope();
        let mut result: R<(V<'ctx>, Ty)> = Ok((self.unit(), Ty::Unit));
        for s in &b.stmts {
            if let Err(e) = self.gen_stmt(s) {
                result = Err(e);
                break;
            }
        }
        if result.is_ok() {
            result = match &b.tail {
                Some(t) => {
                    self.push_frame(false);
                    let r = (|| {
                        let ty = self.ty_of(t)?;
                        let v = self.expr(t)?;
                        Ok((v, ty))
                    })();
                    let ok = r.is_ok();
                    self.pop_frame(ok)?;
                    r
                }
                None => Ok((self.unit(), Ty::Unit)),
            };
        }
        let ok = result.is_ok();
        self.pop_scope(ok)?;
        let (v, ty) = result?;
        Ok((v, if self.dead { Ty::Never } else { ty }))
    }

    fn gen_stmt(&mut self, s: &Stmt) -> R<()> {
        self.push_frame(false);
        let r = self.gen_stmt_inner(s);
        let ok = r.is_ok();
        self.pop_frame(ok)?;
        r
    }

    fn gen_stmt_inner(&mut self, s: &Stmt) -> R<()> {
        match s {
            Stmt::Let { pattern, ty, value, .. } => {
                let annotated = ty.as_ref().map(|t| self.rty(t));
                match value {
                    Some(v) => {
                        let vty = self.ty_of(v)?;
                        let lty = annotated.clone().unwrap_or_else(|| vty.clone());
                        let val = self.expr(v)?;
                        match pattern {
                            Pattern::Ident(n) | Pattern::Mut(n) => {
                                let slot = self.declare_local(n, &lty)?;
                                if vty != Ty::Never {
                                    self.builder.build_store(slot, val)?;
                                }
                            }
                            Pattern::Wildcard => {
                                if vty != Ty::Never {
                                    self.spill_owned(val, &lty)?;
                                }
                            }
                            other => {
                                let tmp = self.spill_owned(val, &lty)?;
                                let mut binds = Vec::new();
                                self.pat_test(other, tmp, &lty, &mut binds, false)?;
                                let pending = self.materialize(binds)?;
                                self.commit_binds(pending)?;
                            }
                        }
                    }
                    None => {
                        let (Pattern::Ident(n) | Pattern::Mut(n)) = pattern else {
                            return Err(CgErr("`let` with a destructuring pattern needs an initializer".into()));
                        };
                        let Some(t) = annotated else {
                            return Err(CgErr(format!("cannot infer the type of `{}`: no annotation and no initializer", n)));
                        };
                        self.declare_local(n, &t)?;
                    }
                }
                Ok(())
            }
            Stmt::Expr(e) => {
                let ety = self.ty_of(e)?;
                let v = self.expr(e)?;
                // an unused owned value (`make();`) is dropped at the end of the statement
                if ety != Ty::Never && !self.dead && self.needs_drop(&ety) {
                    self.spill_owned(v, &ety)?;
                }
                Ok(())
            }
            Stmt::Return(v) => self.gen_return(v.as_ref()),
            Stmt::Break { label, value } => self.gen_break(label, value.as_ref()),
            Stmt::Continue { label } => {
                let idx = self.find_loop(label)?;
                let bb = self.loops[idx].continue_bb;
                let from = self.loops[idx].frames;
                self.emit_frames_from(from)?;
                self.builder.build_unconditional_branch(bb)?;
                self.terminate();
                Ok(())
            }
            Stmt::Yield(e) => self.gen_yield(e),
            // Nested items were hoisted and registered with the module-level items.
            Stmt::Item(_) => Ok(()),
            Stmt::TargetBlock(kind, b) => {
                if matches!(kind, TargetKind::Native | TargetKind::All) {
                    self.gen_block(b)?;
                }
                Ok(())
            }
        }
    }

    fn find_loop(&self, label: &Option<String>) -> R<usize> {
        match label {
            Some(l) => self
                .loops
                .iter()
                .rposition(|c| c.label.as_deref() == Some(l.as_str()))
                .ok_or_else(|| CgErr(format!("label `'{}` does not name an enclosing loop", l))),
            None => {
                if self.loops.is_empty() {
                    Err(CgErr("`break`/`continue` outside of a loop".into()))
                } else {
                    Ok(self.loops.len() - 1)
                }
            }
        }
    }

    fn gen_break(&mut self, label: &Option<String>, value: Option<&Expr>) -> R<()> {
        let idx = self.find_loop(label)?;
        if let Some(e) = value {
            let ety = self.ty_of(e)?;
            let v = self.expr(e)?;
            if let Some((slot, _)) = self.loops[idx].result.clone() {
                if ety != Ty::Never {
                    self.builder.build_store(slot, v)?;
                }
            }
        }
        let bb = self.loops[idx].break_bb;
        let from = self.loops[idx].frames;
        self.emit_frames_from(from)?;
        self.builder.build_unconditional_branch(bb)?;
        self.terminate();
        Ok(())
    }

    fn gen_return(&mut self, v: Option<&Expr>) -> R<()> {
        if self.gen_ctx.is_some() && self.async_item.is_none() {
            // `return;` in a generator ends it (the checker rejected `return value;`)
            return self.gen_finish_body();
        }
        let ret = self.ret_ty.clone();
        let val = match v {
            Some(e) => Some(self.expr_as(e, &ret)?),
            None => None,
        };
        if self.async_item.is_some() {
            // `return v;` in an `async fn`: the value is the future's result
            if self.dead {
                return Ok(());
            }
            let v = if is_unit_like(&ret) { None } else { Some(val.ok_or_else(|| CgErr(format!("`return;` in an async function returning `{}`", ret)))?) };
            return self.async_return(v);
        }
        if is_unit_like(&ret) {
            self.emit_frames_from(0)?;
            self.builder.build_return(None)?;
        } else {
            let v = match val {
                Some(v) => v,
                None => return Err(CgErr(format!("`return;` in a function returning `{}`", ret))),
            };
            self.emit_frames_from(0)?;
            self.abi_return(v)?;
        }
        self.terminate();
        Ok(())
    }

    fn spill(&mut self, v: V<'ctx>, ty: &Ty) -> R<PointerValue<'ctx>> {
        let lt = self.llty(ty)?;
        let p = self.alloca(lt, "tmp")?;
        self.builder.build_store(p, v)?;
        Ok(p)
    }

    pub(super) fn load(&mut self, p: PointerValue<'ctx>, ty: &Ty) -> R<V<'ctx>> {
        let lt = self.llty(ty)?;
        let v = self.builder.build_load(lt, p, "")?;
        if self.packed_ptrs.contains(&(p.as_value_ref() as usize)) {
            if let Some(i) = v.as_instruction_value() {
                let _ = i.set_alignment(1);
            }
        }
        Ok(v)
    }

    /// Evaluates `e`; a diverging (`!`) expression stands in as zero of `want`.
    pub(super) fn expr_as(&mut self, e: &Expr, want: &Ty) -> R<V<'ctx>> {
        let t = self.ty_of(e)?;
        // `String` -> `&str` (a string literal is accepted as `&str`, Doc 5 §2.4): a literal
        // is a static view (no allocation); any other `String` value lends its `{ptr, len}`.
        if t == Ty::StringTy && matches!(want, Ty::Ref(_, i) if **i == Ty::Str) {
            let mut le = e;
            while let Expr::Paren(i) = le {
                le = i;
            }
            if let Expr::Literal(l @ (Literal::Str(_) | Literal::RawStr(_))) = le {
                return self.literal(l, &t, false);
            }
            // lend the bytes of the place (a local is NOT moved); an rvalue lives as a temporary
            let (hp, _) = self.place_or_spill(e)?;
            let h = self.load(hp, &Ty::StringTy)?.into_struct_value();
            let p = self.builder.build_extract_value(h, 0, "sp")?.into_pointer_value();
            let n = self.builder.build_extract_value(h, 1, "sn")?.into_int_value();
            return self.build_slice(p, n);
        }
        let v = self.expr(e)?;
        if t == Ty::Never && *want != Ty::Never {
            return self.zero_of(want);
        }
        Ok(v)
    }

    /// `{ptr, len, cap}` handle value.
    pub(super) fn build_handle(&mut self, p: PointerValue<'ctx>, len: IntValue<'ctx>, cap: IntValue<'ctx>) -> R<V<'ctx>> {
        let st = self.handle_ty();
        let mut agg = st.get_undef();
        agg = self.builder.build_insert_value(agg, p, 0, "")?.into_struct_value();
        agg = self.builder.build_insert_value(agg, len, 1, "")?.into_struct_value();
        agg = self.builder.build_insert_value(agg, cap, 2, "")?.into_struct_value();
        Ok(agg.into())
    }

    /// A heap `String` holding a copy of `bytes` (a string literal in a `String` context).
    /// Compiler-internal: user-level `String` operations are Phase 16.
    fn heap_string(&mut self, bytes: &[u8]) -> R<V<'ctx>> {
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        if bytes.is_empty() {
            return self.build_handle(ptrt.const_null(), ut.const_zero(), ut.const_zero());
        }
        let n = ut.const_int(bytes.len() as u64, false);
        let (fa, _) = self.alloc_fns();
        let p = self.builder.build_call(fa, &[n.into(), ut.const_int(1, false).into()], "str")?;
        let ValueKind::Basic(p) = p.try_as_basic_value() else { return Err(CgErr("internal: alloc result".into())) };
        let p = p.into_pointer_value();
        let src = self.global_str(bytes);
        self.builder.build_memcpy(p, 1, src, 1, n)?;
        self.build_handle(p, n, n)
    }

    /// Copies every pattern binding into a new local. Bindings that own heap memory are NOT yet
    /// owners (the arm's guard may still fail): `commit_binds` moves them out of the scrutinee.
    pub(super) fn materialize(&mut self, binds: Vec<Bind<'ctx>>) -> R<Vec<(PointerValue<'ctx>, PointerValue<'ctx>, Ty)>> {
        let mut pending = Vec::new();
        for b in binds {
            if self.cur_match_by_ref && self.needs_drop(&b.ty) {
                // behind a reference: the binding is a reference to the part, the owner keeps it
                let rty = Ty::Ref(false, Box::new(b.ty.clone()));
                let slot = self.alloca_ty(&rty, &b.name)?;
                self.builder.build_store(slot, b.ptr)?;
                self.locals.last_mut().unwrap().insert(b.name.clone(), (slot, rty));
                continue;
            }
            let v = self.load(b.ptr, &b.ty)?;
            let lt = self.llty(&b.ty)?;
            let slot = self.alloca(lt, &b.name)?;
            if self.needs_drop(&b.ty) {
                self.zero_slot(slot, lt)?;
                pending.push((slot, b.ptr, b.ty.clone()));
            }
            self.locals.last_mut().unwrap().insert(b.name.clone(), (slot, b.ty.clone()));
            self.builder.build_store(slot, v)?;
        }
        Ok(pending)
    }

    /// The bindings now own their parts: zero the source parts and register the locals for drop.
    pub(super) fn commit_binds(&mut self, pending: Vec<(PointerValue<'ctx>, PointerValue<'ctx>, Ty)>) -> R<()> {
        for (slot, src, ty) in pending {
            self.mark_moved(src, &ty)?;
            self.register_local_drop(slot, &ty);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Expressions
    // ------------------------------------------------------------------

    pub(super) fn expr(&mut self, e: &Expr) -> R<V<'ctx>> {
        if let Some((src, dst)) = self.dyn_coercions.get(&(e as *const Expr as usize)).cloned() {
            let v = self.expr_raw(e)?;
            return self.coerce_to_dyn(v, &src, &dst);
        }
        self.expr_raw(e)
    }

    fn expr_raw(&mut self, e: &Expr) -> R<V<'ctx>> {
        match e {
            Expr::Literal(l) => {
                let ty = self.ty_of(e)?;
                if ty == Ty::StringTy {
                    // a string literal in a `String` context is an owned heap `String` (Doc 13 §1.3)
                    match l {
                        Literal::Str(t) => {
                            let inner = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')).ok_or_else(|| CgErr("malformed string literal".into()))?;
                            let bytes = unescape_str(inner).ok_or_else(|| CgErr("invalid escape in string literal".into()))?;
                            return self.heap_string(&bytes);
                        }
                        Literal::RawStr(t) => {
                            let inner = t.strip_prefix("r\"").and_then(|s| s.strip_suffix('"')).ok_or_else(|| CgErr("malformed raw string literal".into()))?;
                            return self.heap_string(inner.as_bytes());
                        }
                        _ => {}
                    }
                }
                self.literal(l, &ty, false)
            }
            Expr::Paren(inner) => self.expr(inner),
            Expr::Ident(name) => self.ident(e, name),
            Expr::TurbofishPath { .. } => Err(CgErr("internal error: an unresolved generic path reached code generation (monomorphization should have removed it)".into())),
            Expr::Path(path) => {
                let ty = self.ty_of(e)?;
                if let [_, variant] = path.as_slice() {
                    if let Some(idx) = self.variant_index(variant, &ty) {
                        return self.make_enum(&ty, idx, Vec::new());
                    }
                }
                unsupported("module/associated paths", 14)
            }
            Expr::Tuple(items) => {
                if items.is_empty() {
                    return Ok(self.unit());
                }
                let ty = self.ty_of(e)?;
                let Ty::Tuple(tys) = &ty else { return Err(CgErr(format!("internal: tuple typed `{}`", ty))) };
                let tys = tys.clone();
                let mut vals = Vec::new();
                for (it, t) in items.iter().zip(tys.iter()) {
                    vals.push(self.expr_as(it, t)?);
                }
                self.build_struct(&ty, vals)
            }
            Expr::StructLit { name, fields, spread } => {
                if spread.is_some() {
                    return unsupported("struct update syntax (`..base`, needs the `Default` trait)", 16);
                }
                let self_name = self.cur_self.as_ref().map(|t| t.to_string());
                let name: &String = &if name == "Self" { self_name.unwrap_or_else(|| name.clone()) } else { name.clone() };
                let Some((decl, _)) = self.structs.get(name).cloned() else {
                    return Err(CgErr(format!("unknown struct `{}`", name)));
                };
                let mut vals = Vec::new();
                for (fname, fty) in &decl {
                    let Some((_, fe)) = fields.iter().find(|(n, _)| n == fname) else {
                        return Err(CgErr(format!("missing field `{}` in `{}`", fname, name)));
                    };
                    vals.push(self.expr_as(fe, fty)?);
                }
                self.build_struct(&Ty::Named(name.clone()), vals)
            }
            Expr::Field { expr: base, name } => {
                let bty = self.ty_of(base)?;
                if self.is_place_expr(base) || matches!(bty, Ty::Ref(..) | Ty::Generic(..)) || self.needs_drop(&bty) {
                    // Read through the place (auto-deref of references, no whole-struct copy).
                    let (p, t) = self.place(e)?;
                    let v = self.load(p, &t)?;
                    if self.needs_drop(&t) {
                        // a partial move out of the struct
                        if self.root_is_borrowed(e) {
                            return Err(CgErr(format!("cannot move the `{}` field (type `{}`) out of a borrowed value", name, t)));
                        }
                        if let Ty::Named(bn) = strip_ref_ty(&bty) {
                            if self.drop_impl_key(bn).is_some() {
                                return Err(CgErr(format!("cannot move the field `{}` (type `{}`) out of `{}`: a type that implements `Drop` cannot be taken apart (Document 6 §9.9, rule 5); borrow the field instead", name, t, bn)));
                            }
                        }
                        self.mark_moved(p, &t)?;
                    }
                    return Ok(v);
                }
                let (idx, _) = self.field_index(&bty, name)?;
                let bv = self.expr(base)?;
                Ok(self.builder.build_extract_value(bv.into_struct_value(), idx, "field")?)
            }
            Expr::Index { .. } => {
                let (p, t) = self.place(e)?;
                if self.needs_drop(&t) {
                    return Err(CgErr(format!("cannot move an element of type `{}` out of an array by indexing (borrow it with `borrow v[i]`)", t)));
                }
                self.load(p, &t)
            }
            Expr::Array(items) => {
                let ty = self.ty_of(e)?;
                if let Ty::Array(et) = &ty {
                    // a growable `[T]` literal: heap buffer + `{ptr, len, cap}` handle (Doc 13 §1 point 3)
                    let et = (**et).clone();
                    let elt = self.llty(&et)?;
                    let ut = self.usize_ty();
                    let n = items.len() as u64;
                    if n == 0 {
                        let nul = self.context.ptr_type(AddressSpace::default()).const_null();
                        return self.build_handle(nul, ut.const_zero(), ut.const_zero());
                    }
                    let esize = self.td.get_abi_size(&elt);
                    let ealign = self.td.get_abi_alignment(&elt) as u64;
                    let bytes = ut.const_int(esize * n, false);
                    let (fa, _) = self.alloc_fns();
                    let call = self.builder.build_call(fa, &[bytes.into(), ut.const_int(ealign.max(1), false).into()], "vec")?;
                    let ValueKind::Basic(p) = call.try_as_basic_value() else { return Err(CgErr("internal: alloc result".into())) };
                    let p = p.into_pointer_value();
                    for (i, it) in items.iter().enumerate() {
                        let v = self.expr_as(it, &et)?;
                        // SAFETY: `i < n`, the number of elements allocated above.
                        let slot = unsafe { self.builder.build_in_bounds_gep(elt, p, &[ut.const_int(i as u64, false)], "slot")? };
                        self.builder.build_store(slot, v)?;
                    }
                    let len = ut.const_int(n, false);
                    return self.build_handle(p, len, len);
                }
                let Ty::Fixed(et, _) = &ty else {
                    return Err(CgErr(format!("array literal of type `{}`", ty)));
                };
                let et = (**et).clone();
                let lt = self.llty(&ty)?.into_array_type();
                let mut agg = lt.get_undef();
                for (i, it) in items.iter().enumerate() {
                    let v = self.expr_as(it, &et)?;
                    agg = self.builder.build_insert_value(agg, v, i as u32, "elem")?.into_array_value();
                }
                Ok(agg.into())
            }
            Expr::ArrayRepeat(elem, _) => {
                // `[x; N]` (Doc 8 §8): `x` is evaluated once and copied into every slot.
                let ty = self.ty_of(e)?;
                let Ty::Fixed(et, n) = &ty else {
                    return Err(CgErr("`[x; N]` length is not a compile-time constant".into()));
                };
                let et = (**et).clone();
                let n = *n;
                let v = self.expr_as(elem, &et)?;
                let lt = self.llty(&ty)?;
                let arr = self.alloca(lt, "repeat")?;
                let ut = self.usize_ty();
                let zero = ut.const_zero();
                let idx = self.alloca(ut.into(), "ri")?;
                self.builder.build_store(idx, zero)?;
                let head = self.new_block("rep.head");
                let body = self.new_block("rep.body");
                let done = self.new_block("rep.done");
                self.builder.build_unconditional_branch(head)?;
                self.builder.position_at_end(head);
                let i = self.builder.build_load(ut, idx, "i")?.into_int_value();
                let more = self.builder.build_int_compare(inkwell::IntPredicate::ULT, i, ut.const_int(n, false), "more")?;
                self.builder.build_conditional_branch(more, body, done)?;
                self.builder.position_at_end(body);
                // SAFETY: `i < n`, the array length.
                let slot = unsafe { self.builder.build_in_bounds_gep(lt, arr, &[zero, i], "slot")? };
                self.builder.build_store(slot, v)?;
                let next = self.builder.build_int_add(i, ut.const_int(1, false), "next")?;
                self.builder.build_store(idx, next)?;
                self.builder.build_unconditional_branch(head)?;
                self.builder.position_at_end(done);
                Ok(self.builder.build_load(lt, arr, "arr")?)
            }
            Expr::Borrow { expr: inner, .. } => {
                let ty = self.ty_of(e)?;
                self.gen_borrow(&ty, inner)
            }
            Expr::MethodCall { receiver, name, args, .. } => self.method_call(receiver, name, args, e as *const Expr as usize),
            Expr::If(i) => {
                let ty = self.ty_of(e)?;
                self.gen_if(i, &ty)
            }
            Expr::Match(m) => {
                let ty = self.ty_of(e)?;
                self.gen_match(m, &ty)
            }
            Expr::Loop(l) => {
                let ty = self.ty_of(e)?;
                self.gen_loop(l, &ty)
            }
            Expr::Block(b) | Expr::Unsafe(b) => Ok(self.gen_block(b)?.0),
            Expr::Unary { op, expr: inner } => self.unary(*op, inner, e),
            Expr::Binary { op, lhs, rhs } => {
                let ty = self.ty_of(e)?;
                self.binary(*op, lhs, rhs, &ty)
            }
            Expr::Assign { op, lhs, rhs } => {
                self.assign(*op, lhs, rhs)?;
                Ok(self.unit())
            }
            Expr::Cast { expr: inner, .. } => {
                let to = self.ty_of(e)?;
                let from = self.ty_of(inner)?;
                let v = self.expr_as(inner, &from)?;
                self.cast(v, &from, &to)
            }
            Expr::Volatile(inner) => {
                // Doc 23 §17.17: an LLVM volatile load with the natural alignment of the scalar
                let ty = self.ty_of(e)?;
                let pv = self.expr(inner)?.into_pointer_value();
                let lt = self.llty(&ty)?;
                let v = self.builder.build_load(lt, pv, "vol")?;
                let align = (self.td.get_abi_alignment(&lt) as u32).max(1);
                if let Some(i) = v.as_instruction_value() {
                    let _ = i.set_volatile(true);
                    let _ = i.set_alignment(align);
                }
                Ok(v)
            }
            Expr::Deref(inner) => {
                let ty = self.ty_of(e)?;
                let ity = self.ty_of(inner)?;
                if matches!(&ity, Ty::Generic(n, _) if n == "Rc" || n == "Arc" || crate::locks::is_guard_generic(n)) {
                    if self.needs_drop(&ty) {
                        return Err(CgErr(format!("cannot move a `{}` out of a shared `{}` (use `.clone()` on the pointer, or borrow through it; a lock guard only lends its value)", ty, ity)));
                    }
                    let (bp, _) = self.place_or_spill(inner)?;
                    let (vp, _) = self.peel_box_place(bp, ity.clone())?;
                    return self.load(vp, &ty);
                }
                if matches!(&ity, Ty::Generic(n, _) if n == "Box") {
                    let (bp, _) = self.place_or_spill(inner)?;
                    let ptrt = self.context.ptr_type(AddressSpace::default());
                    let bptr = self.builder.build_load(ptrt, bp, "box")?.into_pointer_value();
                    let v = self.load(bptr, &ty)?;
                    if self.needs_drop(&ty) {
                        // `*b` moves the content out: only the allocation itself is released
                        let ut = self.usize_ty();
                        let lt = self.llty(&ty)?;
                        let (size, align) = (self.td.get_abi_size(&lt).max(1), (self.td.get_abi_alignment(&lt) as u64).max(1));
                        if let Some(a) = super::drops::box_alloc_arg(&ity) {
                            let bt = self.llty(&ity)?;
                            let ap = self.builder.build_struct_gep(bt, bp, 1, "allocp")?;
                            let alloc = self.builder.build_load(ptrt, ap, "alloc")?.into_pointer_value();
                            self.call_allocator_dealloc(&a, alloc, bptr, ut.const_int(size, false))?;
                        } else {
                            let (_, fd) = self.alloc_fns();
                            self.builder.build_call(fd, &[bptr.into(), ut.const_int(size, false).into(), ut.const_int(align, false).into()], "")?;
                        }
                        self.mark_moved(bp, &ity)?;
                    }
                    return Ok(v);
                }
                let pv = self.expr(inner)?.into_pointer_value();
                self.load(pv, &ty)
            }
            Expr::Propagate(inner) => self.propagate(inner),
            Expr::Call { callee, args } => self.call(e, callee, args),
            Expr::Return(v) => {
                self.gen_return(v.as_deref())?;
                Ok(self.unit())
            }
            Expr::Range { .. } => unsupported("range values outside a `for` loop", 16),
            Expr::Closure(c) => self.gen_closure(e, c),
            Expr::Await(inner) => self.gen_await(inner),
            Expr::Spawn(inner) => self.gen_spawn(inner, false),
            Expr::Select(arms) => self.gen_select(e, arms, false),
            Expr::Query(_) => unsupported("`query` (embedded database)", 18),
            Expr::Yield(inner) => {
                self.gen_yield(inner)?;
                Ok(self.unit())
            }
            Expr::TryCatch { .. } => Err(CgErr("internal: a `try`/`catch` reached codegen without being desugared".into())),
            Expr::Throw(_) => Err(CgErr("`throw` outside a `try` block".into())),
            Expr::Styled { .. } | Expr::Layout { .. } | Expr::ComponentChildren { .. } | Expr::EventHandler { .. } => unsupported("UI expressions", 19),
        }
    }

    fn ident(&mut self, e: &Expr, name: &str) -> R<V<'ctx>> {
        if let Some((p, t)) = self.lookup_local(name) {
            let v = self.load(p, &t)?;
            // a function value moves out only when it owns its environment
            if matches!(t, Ty::Fn(..)) {
                self.fn_value_moved(p)?;
                return Ok(v);
            }
            // reading an owning local by value moves it out
            if self.needs_drop(&t) {
                if self.is_ref_param_local(p, &t) {
                    return Err(CgErr(format!("cannot move `{}` out of a borrowed parameter", name)));
                }
                if self.ref_captured.contains(&(p.as_value_ref() as usize)) {
                    return Err(CgErr(format!("cannot move `{}` out of a closure that only borrows it: write `move |..| ..` so the closure owns it", name)));
                }
                self.mark_moved(p, &t)?;
            }
            return Ok(v);
        }
        if let Some((ce, cty)) = self.consts.get(name).cloned() {
            // Document 3: a `const` is inlined at every use site.
            self.const_depth += 1;
            if self.const_depth > 64 {
                self.const_depth -= 1;
                return Err(CgErr(format!("constant `{}` refers to itself", name)));
            }
            let v = self.expr_as(ce, &cty);
            self.const_depth -= 1;
            return v;
        }
        if let Some((p, t)) = self.statics.get(name).cloned() {
            return self.load(p, &t);
        }
        if name == "None" {
            let ty = self.ty_of(e)?;
            if let Some(idx) = self.variant_index("None", &ty) {
                return self.make_enum(&ty, idx, Vec::new());
            }
            return Err(CgErr("cannot determine the type of `None` here".into()));
        }
        if self.fns.contains_key(name) {
            return self.fn_item_value(name);
        }
        Err(CgErr(format!("undefined variable `{}`", name)))
    }

    // ---- literals ------------------------------------------------------

    pub(super) fn int_const(&mut self, ty: &Ty, v: u128, neg: bool) -> R<V<'ctx>> {
        let lt = self.llty(ty)?.into_int_type();
        let bits = lt.get_bit_width();
        let ok = if is_signed(ty) {
            let limit: u128 = 1u128 << (bits - 1);
            if neg { v <= limit } else { v < limit }
        } else {
            !neg && (bits == 128 || v < (1u128 << bits))
        };
        if !ok {
            return Err(CgErr(format!("integer literal `{}{}` is out of range for `{}`", if neg { "-" } else { "" }, v, ty)));
        }
        let raw: u128 = if neg { (!v).wrapping_add(1) } else { v };
        Ok(if bits > 64 {
            lt.const_int_arbitrary_precision(&[raw as u64, (raw >> 64) as u64]).into()
        } else {
            lt.const_int(raw as u64, false).into()
        })
    }

    pub(super) fn literal(&mut self, l: &Literal, ty: &Ty, neg: bool) -> R<V<'ctx>> {
        let int_val = match l {
            Literal::Int(t) => Some(parse_int_text(t, None)),
            Literal::IntHex(t) => Some(parse_int_text(t, Some(("0x", 16)))),
            Literal::IntOct(t) => Some(parse_int_text(t, Some(("0o", 8)))),
            Literal::IntBin(t) => Some(parse_int_text(t, Some(("0b", 2)))),
            _ => None,
        };
        if let Some(parsed) = int_val {
            let v = parsed.ok_or_else(|| CgErr("malformed or oversized integer literal".into()))?;
            if is_float(ty) {
                let f = if neg { -(v as f64) } else { v as f64 };
                return Ok(self.llty(ty)?.into_float_type().const_float(f).into());
            }
            if !is_int(ty) {
                return Err(CgErr(format!("an integer literal cannot have type `{}`", ty)));
            }
            return self.int_const(ty, v, neg);
        }
        match l {
            Literal::Float(t) => {
                let body: String = t.chars().filter(|c| *c != '_').collect();
                let body = body.trim_end_matches("f32").trim_end_matches("f64").to_string();
                let f: f64 = body.parse().map_err(|_| CgErr(format!("malformed float literal `{}`", t)))?;
                let f = if neg { -f } else { f };
                if !is_float(ty) {
                    return Err(CgErr(format!("a float literal cannot have type `{}`", ty)));
                }
                Ok(self.llty(ty)?.into_float_type().const_float(f).into())
            }
            Literal::Bool(b) => Ok(self.int_ty(1).const_int(*b as u64, false).into()),
            Literal::Char(t) => {
                let inner = t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).ok_or_else(|| CgErr(format!("malformed char literal {}", t)))?;
                let mut it = inner.chars().peekable();
                let cp = unescape_char(&mut it).ok_or_else(|| CgErr(format!("invalid escape in char literal {}", t)))?;
                Ok(self.int_ty(32).const_int(cp as u64, false).into())
            }
            Literal::Str(t) => {
                let inner = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')).ok_or_else(|| CgErr("malformed string literal".into()))?;
                let bytes = unescape_str(inner).ok_or_else(|| CgErr("invalid escape in string literal".into()))?;
                Ok(self.str_const(&bytes))
            }
            Literal::RawStr(t) => {
                let inner = t.strip_prefix("r\"").and_then(|s| s.strip_suffix('"')).ok_or_else(|| CgErr("malformed raw string literal".into()))?;
                Ok(self.str_const(inner.as_bytes()))
            }
            Literal::Null => match ty {
                Ty::RawPtr(..) => Ok(self.context.ptr_type(AddressSpace::default()).const_null().into()),
                _ => Err(CgErr("`null` has no type here: it is only valid where a raw pointer type is expected (Document 23 §17.9)".into())),
            },
            _ => unreachable!(),
        }
    }

    fn str_const(&mut self, bytes: &[u8]) -> V<'ctx> {
        let p = self.global_str(bytes);
        let len = self.int_ty(self.ptr_bits()).const_int(bytes.len() as u64, false);
        self.context.const_struct(&[p.into(), len.into()], false).into()
    }

    // ---- aggregates ----------------------------------------------------

    fn build_struct(&mut self, ty: &Ty, vals: Vec<V<'ctx>>) -> R<V<'ctx>> {
        let st = self.llty(ty)?.into_struct_type();
        let mut agg = st.get_undef();
        for (i, v) in vals.into_iter().enumerate() {
            agg = self.builder.build_insert_value(agg, v, i as u32, "agg")?.into_struct_value();
        }
        if let Some(fi) = self.drop_flag_index(ty) {
            agg = self.builder.build_insert_value(agg, self.context.i8_type().const_int(1, false), fi, "live")?.into_struct_value();
        }
        Ok(agg.into())
    }

    /// Index and type of a named/positional field of a struct, tuple or tuple struct.
    fn field_index(&mut self, base: &Ty, field: &str) -> R<(u32, Ty)> {
        match base {
            Ty::Named(n) => {
                let Some((fields, _)) = self.structs.get(n) else {
                    return Err(CgErr(format!("`{}` is not a struct", n)));
                };
                fields
                    .iter()
                    .position(|(f, _)| f == field)
                    .map(|i| (i as u32, fields[i].1.clone()))
                    .ok_or_else(|| CgErr(format!("struct `{}` has no field `{}`", n, field)))
            }
            Ty::Tuple(ts) => {
                let i: usize = field.parse().map_err(|_| CgErr(format!("tuple has no field `{}`", field)))?;
                ts.get(i).map(|t| (i as u32, t.clone())).ok_or_else(|| CgErr(format!("tuple has no field `{}`", field)))
            }
            other => Err(CgErr(format!("type `{}` has no fields", other))),
        }
    }

    pub(super) fn variant_index(&self, name: &str, ty: &Ty) -> Option<usize> {
        let last = name.rsplit("::").next().unwrap_or(name);
        self.variants_of(ty)?.iter().position(|(n, _)| n == last)
    }

    pub(super) fn make_enum(&mut self, ty: &Ty, idx: usize, vals: Vec<V<'ctx>>) -> R<V<'ctx>> {
        let layout = self.enum_layout(ty)?;
        let tmp = self.alloca(layout.llty.into(), "enum")?;
        let tag = self.builder.build_struct_gep(layout.llty, tmp, 0, "tag")?;
        self.builder.build_store(tag, self.int_ty(32).const_int(idx as u64, false))?;
        if let Some(fi) = self.drop_flag_index(ty) {
            let lp = self.builder.build_struct_gep(layout.llty, tmp, fi, "live")?;
            self.builder.build_store(lp, self.context.i8_type().const_int(1, false))?;
        }
        if !vals.is_empty() {
            let payload = self.builder.build_struct_gep(layout.llty, tmp, 1, "payload")?;
            for (i, v) in vals.into_iter().enumerate() {
                let fp = self.builder.build_struct_gep(layout.variants[idx], payload, i as u32, "f")?;
                self.builder.build_store(fp, v)?;
            }
        }
        Ok(self.builder.build_load(layout.llty, tmp, "")?)
    }

    pub(super) fn enum_tag(&mut self, ty: &Ty, place: PointerValue<'ctx>) -> R<IntValue<'ctx>> {
        let layout = self.enum_layout(ty)?;
        let tp = self.builder.build_struct_gep(layout.llty, place, 0, "tag")?;
        Ok(self.builder.build_load(self.int_ty(32), tp, "tag")?.into_int_value())
    }

    fn payload_ptr(&mut self, ty: &Ty, place: PointerValue<'ctx>, variant: usize, field: usize) -> R<PointerValue<'ctx>> {
        let layout = self.enum_layout(ty)?;
        let payload = self.builder.build_struct_gep(layout.llty, place, 1, "payload")?;
        Ok(self.builder.build_struct_gep(layout.variants[variant], payload, field as u32, "pf")?)
    }

    // ---- places / assignment ---------------------------------------------

    pub(super) fn is_place_expr(&self, e: &Expr) -> bool {
        match e {
            Expr::Paren(i) => self.is_place_expr(i),
            Expr::Ident(n) => self.lookup_local(n).is_some() || self.statics.contains_key(n.as_str()),
            Expr::Field { .. } | Expr::Index { .. } | Expr::Deref(_) => true,
            _ => false,
        }
    }

    /// Follows `Box` layers: `p` addresses a value of type `ty`; returns the address and type of the
    /// content when `ty` is a `Box<T>` (repeatedly), otherwise `p` and `ty` unchanged.
    pub(super) fn peel_box_place(&mut self, mut p: PointerValue<'ctx>, mut ty: Ty) -> R<(PointerValue<'ctx>, Ty)> {
        let ptrt = self.context.ptr_type(AddressSpace::default());
        loop {
            match &ty {
                Ty::Generic(n, a) if n == "Box" => {
                    let Some(crate::types::GenericArg::Type(inner)) = a.first() else { return Err(CgErr("internal: `Box` without a type argument".into())) };
                    let inner = inner.clone();
                    p = self.builder.build_load(ptrt, p, "boxed")?.into_pointer_value();
                    ty = inner;
                }
                Ty::Generic(n, a) if (n == "Rc" || n == "Arc") && !a.is_empty() => {
                    let Some(crate::types::GenericArg::Type(inner)) = a.first() else { return Err(CgErr("internal: `Rc` without a type argument".into())) };
                    let inner = inner.clone();
                    if matches!(inner, Ty::DynTrait(..)) {
                        return Err(CgErr(format!("`{}` points at an unsized trait object: call its trait methods directly (`rc.method()`); it cannot be dereferenced into a value", ty)));
                    }
                    let obj = self.builder.build_load(ptrt, p, "rcobj")?.into_pointer_value();
                    let objt = self.rc_obj_ty(&inner)?;
                    p = self.builder.build_struct_gep(objt, obj, 2, "rcval")?;
                    ty = inner;
                }
                // a lock guard derefs like a `Box`: the slot holds a pointer to the lock, the value is inside it
                Ty::Generic(n, a) if crate::locks::is_guard_generic(n) && !a.is_empty() => {
                    let Some(crate::types::GenericArg::Type(inner)) = a.first() else { return Err(CgErr("internal: guard without a type argument".into())) };
                    let inner = inner.clone();
                    let g = self.builder.build_load(ptrt, p, "guard")?.into_pointer_value();
                    p = self.guard_value_ptr(&ty, g)?;
                    ty = inner;
                }
                _ => return Ok((p, ty)),
            }
        }
    }

    /// Is the receiver an `Rc`/`Arc` (or goes through one)?
    fn through_shared(&self, e: &Expr) -> bool {
        let is_rc = |x: &Expr| {
            let mut t = match self.ty_of(x) { Ok(t) => t, Err(_) => return false };
            while let Ty::Ref(_, i) = t {
                t = *i;
            }
            matches!(&t, Ty::Generic(n, _) if n == "Rc" || n == "Arc" || n == "RwLockReadGuard")
        };
        match e {
            Expr::Paren(i) => self.through_shared(i),
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => is_rc(expr) || self.through_shared(expr),
            Expr::Deref(inner) => is_rc(inner) || self.through_shared(inner),
            other => is_rc(other),
        }
    }

    /// Does the place expression `e` live behind a reference / `borrow` parameter?
    fn root_is_borrowed(&self, e: &Expr) -> bool {
        match e {
            Expr::Paren(i) => self.root_is_borrowed(i),
            Expr::Field { expr, .. } => {
                matches!(self.ty_of(expr), Ok(Ty::Ref(..))) || matches!(self.ty_of(expr), Ok(Ty::Generic(ref n, _)) if n == "Rc" || n == "Arc") || self.root_is_borrowed(expr)
            }
            Expr::Index { expr, .. } => matches!(self.ty_of(expr), Ok(Ty::Ref(..))) || self.root_is_borrowed(expr),
            Expr::Deref(_) => true,
            Expr::Ident(n) => match self.lookup_local(n) {
                Some((p, ty)) => self.is_ref_param_local(p, &ty) || matches!(ty, Ty::Ref(..)),
                None => true,
            },
            _ => false,
        }
    }

    /// The memory location of `e`; an rvalue is first spilled to a temporary.
    pub(super) fn place_or_spill(&mut self, e: &Expr) -> R<(PointerValue<'ctx>, Ty)> {
        if self.is_place_expr(e) {
            return self.place(e);
        }
        let ty = self.ty_of(e)?;
        let v = self.expr_as(e, &ty)?;
        let p = self.spill_owned(v, &ty)?;
        Ok((p, ty))
    }

    pub(super) fn place(&mut self, e: &Expr) -> R<(PointerValue<'ctx>, Ty)> {
        match e {
            Expr::Ident(n) => {
                if let Some(x) = self.lookup_local(n) {
                    return Ok(x);
                }
                if let Some(x) = self.statics.get(n.as_str()) {
                    return Ok(x.clone());
                }
                if let Some((ce, cty)) = self.consts.get(n.as_str()).cloned() {
                    let v = self.expr_as(ce, &cty)?;
                    let p = self.spill(v, &cty)?;
                    return Ok((p, cty));
                }
                Err(CgErr(format!("undefined variable `{}`", n)))
            }
            Expr::Paren(i) => self.place(i),
            Expr::Field { expr: base, name } => {
                let bty = self.ty_of(base)?;
                let (bp, st_ty) = match &bty {
                    Ty::Ref(_, inner) => {
                        // auto-deref: the reference value is the pointer to the struct
                        let mut v = self.expr(base)?;
                        let mut cur: Ty = (**inner).clone();
                        while let Ty::Ref(_, i2) = &cur {
                            let lt = self.llty(i2)?;
                            v = self.builder.build_load(lt, v.into_pointer_value(), "deref")?;
                            cur = (**i2).clone();
                        }
                        (v.into_pointer_value(), cur)
                    }
                    other => {
                        let (p, t) = self.place_or_spill(base)?;
                        let _ = other;
                        (p, t)
                    }
                };
                let (bp, st_ty) = self.peel_box_place(bp, st_ty)?;
                let (idx, fty) = self.field_index(&st_ty, name)?;
                let st = self.llty(&st_ty)?;
                let fp = self.builder.build_struct_gep(st, bp, idx, "fp")?;
                if let Ty::Named(sn) = &st_ty {
                    if matches!(self.struct_layout.get(sn), Some((true, _))) {
                        self.packed_ptrs.insert(fp.as_value_ref() as usize);
                    }
                }
                Ok((fp, fty))
            }
            Expr::Index { expr: base, index } => self.index_place(base, index),
            Expr::Deref(inner) => {
                let ty = self.ty_of(e)?;
                let ity = self.ty_of(inner)?;
                if matches!(&ity, Ty::Generic(n, _) if n == "Rc" || n == "Arc" || crate::locks::is_guard_generic(n)) {
                    let (bp, _) = self.place_or_spill(inner)?;
                    let (vp, _) = self.peel_box_place(bp, ity.clone())?;
                    return Ok((vp, ty));
                }
                if matches!(&ity, Ty::Generic(n, _) if n == "Box") {
                    let (bp, _) = self.place_or_spill(inner)?;
                    let ptrt = self.context.ptr_type(AddressSpace::default());
                    let bptr = self.builder.build_load(ptrt, bp, "box")?.into_pointer_value();
                    return Ok((bptr, ty));
                }
                let pv = self.expr(inner)?.into_pointer_value();
                Ok((pv, ty))
            }
            Expr::Volatile(inner) => {
                let ty = self.ty_of(e)?;
                let pv = self.expr(inner)?.into_pointer_value();
                Ok((pv, ty))
            }
            _ => Err(CgErr("invalid assignment target: the left side of `=` must be a variable, a field, an element or a `*` dereference (Document 4)".into())),
        }
    }

    // ---- arrays, slices, references (Phase 11a) -------------------------------

    pub(super) fn usize_ty(&self) -> IntType<'ctx> {
        self.int_ty(self.ptr_bits())
    }

    /// Converts an integer index/bound to pointer width. A negative signed
    /// value becomes a huge unsigned one and so fails the bounds check.
    fn to_usize(&mut self, v: V<'ctx>, ty: &Ty) -> R<IntValue<'ctx>> {
        if !is_int(ty) || matches!(ty, Ty::I128 | Ty::U128) {
            return Err(CgErr(format!("an index must be a (non-128-bit) integer, found `{}`", ty)));
        }
        let iv = v.into_int_value();
        let ut = self.usize_ty();
        let (fb, tb) = (iv.get_type().get_bit_width(), ut.get_bit_width());
        Ok(if fb == tb {
            iv
        } else if fb > tb {
            self.builder.build_int_truncate(iv, ut, "")?
        } else if is_signed(ty) {
            self.builder.build_int_s_extend(iv, ut, "")?
        } else {
            self.builder.build_int_z_extend(iv, ut, "")?
        })
    }

    /// `__mtn_oob(len, idx)` / `__mtn_slice_oob(lo, hi, len)`: print the
    /// Document 22 §8 style message and exit with code 101.
    fn oob_fn(&mut self, name: &str, nargs: usize, fmt: &str) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            return f;
        }
        let i32t = self.context.i32_type();
        let i64t = self.int_ty(64);
        let ptr = self.context.ptr_type(AddressSpace::default());
        let dprintf = self.get_extern("dprintf", Some(i32t.into()), &[i32t.into(), ptr.into()], true);
        let exit = self.get_extern("exit", None, &[i32t.into()], false);
        self.noreturn(exit);
        let ut = self.usize_ty();
        let params: Vec<BasicMetadataTypeEnum> = (0..nargs).map(|_| ut.into()).collect();
        let ft = self.context.void_type().fn_type(&params, false);
        let f = self.module.add_function(name, ft, None);
        self.noreturn(f);
        let bb = self.context.append_basic_block(f, "entry");
        let fmtp = self.c_str(fmt);
        let b = self.context.create_builder();
        b.position_at_end(bb);
        let mut args: Vec<BasicMetadataValueEnum> = vec![i32t.const_int(2, false).into(), fmtp.into()];
        for i in 0..nargs {
            let p = f.get_nth_param(i as u32).unwrap().into_int_value();
            let w = if p.get_type().get_bit_width() < 64 { b.build_int_z_extend(p, i64t, "").unwrap() } else { p };
            args.push(w.into());
        }
        b.build_call(dprintf, &args, "").unwrap();
        b.build_call(exit, &[i32t.const_int(101, false).into()], "").unwrap();
        b.build_unreachable().unwrap();
        f
    }

    fn bounds_check(&mut self, idx: IntValue<'ctx>, len: IntValue<'ctx>) -> R<()> {
        let oob = self.builder.build_int_compare(IntPredicate::UGE, idx, len, "oob")?;
        let f = self.oob_fn("__mtn_oob", 2, "thread 'main' panicked: index out of bounds: the length is %llu but the index is %llu\n");
        let fail = self.new_block("oob");
        let ok = self.new_block("inbounds");
        self.builder.build_conditional_branch(oob, fail, ok)?;
        self.builder.position_at_end(fail);
        self.builder.build_call(f, &[len.into(), idx.into()], "")?;
        self.builder.build_unreachable()?;
        self.position(ok);
        Ok(())
    }

    /// For an array-like expression: (data pointer, element type, length, whether the data is `[N x T]` or `T*`).
    fn array_parts(&mut self, base: &Expr) -> R<(PointerValue<'ctx>, Ty, IntValue<'ctx>, Option<Ty>)> {
        let bty = self.ty_of(base)?;
        let ut = self.usize_ty();
        match &bty {
            Ty::Fixed(t, n) => {
                let (p, _) = self.place_or_spill(base)?;
                Ok((p, (**t).clone(), ut.const_int(*n, false), Some(bty.clone())))
            }
            Ty::Ref(_, inner) => match inner.as_ref() {
                Ty::Fixed(t, n) => {
                    let p = self.expr(base)?.into_pointer_value();
                    Ok((p, (**t).clone(), ut.const_int(*n, false), Some((**inner).clone())))
                }
                Ty::Array(t) => {
                    let sv = self.expr(base)?.into_struct_value();
                    let data = self.builder.build_extract_value(sv, 0, "data")?.into_pointer_value();
                    let len = self.builder.build_extract_value(sv, 1, "len")?.into_int_value();
                    Ok((data, (**t).clone(), len, None))
                }
                other => Err(CgErr(format!("cannot index into `&{}`", other))),
            },
            Ty::Array(t) => {
                // a growable `[T]`: read `{ptr, len, cap}` from its place
                let (hp, _) = self.place_or_spill(base)?;
                let ht = self.handle_ty();
                let data_p = self.builder.build_struct_gep(ht, hp, 0, "dp")?;
                let len_p = self.builder.build_struct_gep(ht, hp, 1, "lp")?;
                let ptrt = self.context.ptr_type(AddressSpace::default());
                let data = self.builder.build_load(ptrt, data_p, "data")?.into_pointer_value();
                let len = self.builder.build_load(ut, len_p, "len")?.into_int_value();
                Ok((data, (**t).clone(), len, None))
            }
            other => Err(CgErr(format!("cannot index into type `{}`", other))),
        }
    }

    fn elem_ptr(&mut self, data: PointerValue<'ctx>, elem: &Ty, arr_ty: &Option<Ty>, idx: IntValue<'ctx>) -> R<PointerValue<'ctx>> {
        let zero = self.usize_ty().const_zero();
        // SAFETY: the index was bounds-checked against the array length just above.
        unsafe {
            Ok(match arr_ty {
                Some(at) => {
                    let lt = self.llty(at)?;
                    self.builder.build_in_bounds_gep(lt, data, &[zero, idx], "elem")?
                }
                None => {
                    let lt = self.llty(elem)?;
                    self.builder.build_in_bounds_gep(lt, data, &[idx], "elem")?
                }
            })
        }
    }

    fn index_place(&mut self, base: &Expr, index: &Expr) -> R<(PointerValue<'ctx>, Ty)> {
        let mut ie = index;
        while let Expr::Paren(i) = ie {
            ie = i;
        }
        if matches!(ie, Expr::Range { .. }) {
            return Err(CgErr("a range index `a[lo..hi]` makes a slice: write `borrow a[lo..hi]`".into()));
        }
        let (data, elem, len, arr_ty) = self.array_parts(base)?;
        let ity = self.ty_of(index)?;
        let iv = self.expr_as(index, &ity)?;
        let idx = self.to_usize(iv, &ity)?;
        self.bounds_check(idx, len)?;
        let p = self.elem_ptr(data, &elem, &arr_ty, idx)?;
        Ok((p, elem))
    }

    /// `borrow x` / `borrow mut x` with result type `ty`.
    fn gen_borrow(&mut self, ty: &Ty, inner: &Expr) -> R<V<'ctx>> {
        let mut ie = inner;
        while let Expr::Paren(i) = ie {
            ie = i;
        }
        // `borrow a[lo..hi]` -> a slice view
        if let Expr::Index { expr: base, index } = ie {
            let mut ix: &Expr = index;
            while let Expr::Paren(i) = ix {
                ix = i;
            }
            if let Expr::Range { lo, hi, inclusive } = ix {
                let (data, elem, len, arr_ty) = self.array_parts(base)?;
                let (lt, ht) = (self.ty_of(lo)?, self.ty_of(hi)?);
                let lv = self.expr_as(lo, &lt)?;
                let hv = self.expr_as(hi, &ht)?;
                let lo_i = self.to_usize(lv, &lt)?;
                let mut hi_i = self.to_usize(hv, &ht)?;
                let ut = self.usize_ty();
                if *inclusive {
                    // `lo..=hi` is `lo..hi+1`; `hi == usize::MAX` can never be in range.
                    let full = self.builder.build_int_compare(IntPredicate::EQ, hi_i, ut.const_all_ones(), "")?;
                    let f = self.oob_fn("__mtn_slice_oob", 3, "thread 'main' panicked: slice range out of bounds: the range is %llu..%llu but the length is %llu\n");
                    let fail = self.new_block("slice_oob");
                    let ok = self.new_block("slice_ok");
                    self.builder.build_conditional_branch(full, fail, ok)?;
                    self.builder.position_at_end(fail);
                    self.builder.build_call(f, &[lo_i.into(), hi_i.into(), len.into()], "")?;
                    self.builder.build_unreachable()?;
                    self.position(ok);
                    hi_i = self.builder.build_int_add(hi_i, ut.const_int(1, false), "")?;
                }
                let bad_order = self.builder.build_int_compare(IntPredicate::UGT, lo_i, hi_i, "")?;
                let bad_end = self.builder.build_int_compare(IntPredicate::UGT, hi_i, len, "")?;
                let bad = self.builder.build_or(bad_order, bad_end, "bad")?;
                let f = self.oob_fn("__mtn_slice_oob", 3, "thread 'main' panicked: slice range out of bounds: the range is %llu..%llu but the length is %llu\n");
                let fail = self.new_block("slice_oob");
                let ok = self.new_block("slice_ok");
                self.builder.build_conditional_branch(bad, fail, ok)?;
                self.builder.position_at_end(fail);
                self.builder.build_call(f, &[lo_i.into(), hi_i.into(), len.into()], "")?;
                self.builder.build_unreachable()?;
                self.position(ok);
                let start = self.elem_ptr_raw(data, &elem, &arr_ty, lo_i)?;
                let n = self.builder.build_int_sub(hi_i, lo_i, "n")?;
                return self.build_slice(start, n);
            }
        }
        match ty {
            Ty::Ref(_, target) if matches!(**target, Ty::Array(_)) => {
                let ity = self.ty_of(inner)?;
                let ut = self.usize_ty();
                match &ity {
                    Ty::Fixed(_, n) => {
                        let (p, _) = self.place_or_spill(inner)?;
                        self.build_slice(p, ut.const_int(*n, false))
                    }
                    // a growable `[T]` lends its `{ptr, len}` as a slice view
                    Ty::Array(_) => {
                        let (hp, _) = self.place_or_spill(inner)?;
                        let ht = self.handle_ty();
                        let ptrt = self.context.ptr_type(AddressSpace::default());
                        let dp = self.builder.build_struct_gep(ht, hp, 0, "dp")?;
                        let lp = self.builder.build_struct_gep(ht, hp, 1, "lp")?;
                        let data = self.builder.build_load(ptrt, dp, "data")?.into_pointer_value();
                        let len = self.builder.build_load(ut, lp, "len")?.into_int_value();
                        self.build_slice(data, len)
                    }
                    Ty::Ref(_, i2) => match i2.as_ref() {
                        Ty::Array(_) => self.expr(inner),
                        Ty::Fixed(_, n) => {
                            let p = self.expr(inner)?.into_pointer_value();
                            self.build_slice(p, ut.const_int(*n, false))
                        }
                        other => Err(CgErr(format!("cannot borrow `{}` as a slice", other))),
                    },
                    other => Err(CgErr(format!("cannot borrow `{}` as a slice", other))),
                }
            }
            _ => {
                let (p, _) = self.place_or_spill(inner)?;
                Ok(p.into())
            }
        }
    }

    /// Pointer to element `idx` WITHOUT a bounds check (the caller checked the range).
    fn elem_ptr_raw(&mut self, data: PointerValue<'ctx>, elem: &Ty, arr_ty: &Option<Ty>, idx: IntValue<'ctx>) -> R<PointerValue<'ctx>> {
        self.elem_ptr(data, elem, arr_ty, idx)
    }

    fn build_slice(&mut self, data: PointerValue<'ctx>, len: IntValue<'ctx>) -> R<V<'ctx>> {
        let st = self.str_ty();
        let mut agg = st.get_undef();
        agg = self.builder.build_insert_value(agg, data, 0, "")?.into_struct_value();
        agg = self.builder.build_insert_value(agg, len, 1, "")?.into_struct_value();
        Ok(agg.into())
    }

    // ---- calls: arguments, methods, associated functions ---------------------

    /// One argument for parameter `p` (Document 10 §2, Document 6 §3).
    fn gen_arg(&mut self, p: &ParamInfo<'a>, arg: &Expr) -> R<V<'ctx>> {
        match p.mode {
            PMode::Value | PMode::Variadic => self.expr_as(arg, &p.ty),
            // `borrow dyn Trait`: the argument is (or is coerced to) a `&dyn Trait` fat pointer
            PMode::Ref(_) if matches!(p.ty, Ty::DynTrait(..)) => self.expr(arg),
            PMode::Ref(want_mut) => {
                let mut a = arg;
                while let Expr::Paren(i) = a {
                    a = i;
                }
                if let Expr::Borrow { mutable, expr: inner } = a {
                    if want_mut && !*mutable {
                        return Err(CgErr(format!("parameter `{}` is `borrow mut`: pass `borrow mut <place>`", p.name)));
                    }
                    let (ptr, _) = self.place_or_spill(inner)?;
                    return Ok(ptr.into());
                }
                let t = self.ty_of(a)?;
                if matches!(t, Ty::Ref(..)) {
                    return self.expr(a);
                }
                Err(CgErr(format!("the argument for the `borrow` parameter `{}` must be written `borrow <place>`", p.name)))
            }
        }
    }

    /// Matches call arguments to parameters: positional first, then named
    /// (any order), defaults for the rest, extras into the variadic slice.
    pub(super) fn resolve_args(&mut self, fname: &str, params: &[ParamInfo<'a>], args: &[Arg]) -> R<Vec<V<'ctx>>> {
        let n = params.len();
        let var_idx = params.iter().position(|p| p.mode == PMode::Variadic);
        let fixed_n = var_idx.unwrap_or(n);
        let mut slots: Vec<Option<V<'ctx>>> = vec![None; n];
        let mut extra: Vec<V<'ctx>> = Vec::new();
        let mut seen_named = false;
        let mut pos = 0usize;
        for a in args {
            match &a.name {
                None => {
                    if seen_named {
                        return Err(CgErr(format!("call to `{}`: a positional argument cannot follow a named argument", fname)));
                    }
                    if pos < fixed_n {
                        let p = params[pos].clone();
                        slots[pos] = Some(self.gen_arg(&p, &a.value)?);
                    } else if let Some(vi) = var_idx {
                        let et = params[vi].ty.clone();
                        extra.push(self.expr_as(&a.value, &et)?);
                    } else {
                        return Err(CgErr(format!("`{}` takes {} argument(s), but more were given", fname, n)));
                    }
                    pos += 1;
                }
                Some(nm) => {
                    seen_named = true;
                    let Some(i) = params.iter().position(|p| &p.name == nm && p.mode != PMode::Variadic) else {
                        return Err(CgErr(format!("`{}` has no parameter named `{}` (Document 10 §2.2: named arguments must match the declared names)", fname, nm)));
                    };
                    if slots[i].is_some() {
                        return Err(CgErr(format!("call to `{}`: parameter `{}` is given twice", fname, nm)));
                    }
                    let p = params[i].clone();
                    slots[i] = Some(self.gen_arg(&p, &a.value)?);
                }
            }
        }
        let mut out = Vec::new();
        for (i, p) in params.iter().enumerate() {
            if p.mode == PMode::Variadic {
                out.push(self.variadic_slice(&p.ty, &extra)?);
                continue;
            }
            match slots[i].take() {
                Some(v) => out.push(v),
                None => match p.default {
                    Some(d) => out.push(self.expr_as(d, &p.ty)?),
                    None => return Err(CgErr(format!("call to `{}` is missing the argument for parameter `{}`", fname, p.name))),
                },
            }
        }
        Ok(out)
    }

    /// The extra arguments of a variadic call, as a stack array viewed as a slice.
    fn variadic_slice(&mut self, elem: &Ty, vals: &[V<'ctx>]) -> R<V<'ctx>> {
        let et = self.llty(elem)?;
        let arr_ty = et.array_type(vals.len() as u32);
        let slot = self.alloca(arr_ty.into(), "varargs")?;
        let zero = self.usize_ty().const_zero();
        for (i, v) in vals.iter().enumerate() {
            let idx = self.usize_ty().const_int(i as u64, false);
            // SAFETY: `i < vals.len()`, the array's length.
            let ep = unsafe { self.builder.build_in_bounds_gep(arr_ty, slot, &[zero, idx], "va")? };
            self.builder.build_store(ep, *v)?;
        }
        let len = self.usize_ty().const_int(vals.len() as u64, false);
        self.build_slice(slot, len)
    }

    /// Is `p` (the address of local `name`) a parameter of the current function that
    /// carries a reference from the caller? (a `borrow` parameter, or a by-value
    /// parameter of reference type) -- such memory outlives the tail-call jump.
    pub(super) fn is_ref_param_local(&self, p: PointerValue<'ctx>, ty: &Ty) -> bool {
        self.tail_params.iter().any(|slot| match slot {
            TailSlot::Phi(phi) => phi.as_basic_value().into_pointer_value() == p,
            TailSlot::Slot(sp) => *sp == p && matches!(ty, Ty::Ref(..)),
        })
    }

    /// Does the PLACE `e` live in memory that survives a tail-call jump (not in a
    /// local of the current frame)? Conservative: unknown shapes answer `false`.
    fn place_safe(&self, e: &Expr) -> bool {
        match e {
            Expr::Paren(i) => self.place_safe(i),
            Expr::Field { expr, .. } | Expr::Index { expr, .. } => self.place_safe(expr),
            Expr::Deref(_) => true, // a raw pointer: the user's responsibility (`unsafe`)
            Expr::Ident(n) => match self.lookup_local(n) {
                Some((p, ty)) => self.is_ref_param_local(p, &ty),
                None => true, // a `static`/global
            },
            _ => false,
        }
    }

    /// May the tail-call argument expression `e` be passed on across the jump?
    /// Values are always fine; references must not point into the current frame.
    fn frame_safe(&self, e: &Expr) -> R<bool> {
        let has_ref = ty_has_ref(&self.ty_of(e).unwrap_or(Ty::Unit));
        Ok(match e {
            Expr::Paren(i) => return self.frame_safe(i),
            Expr::Borrow { expr, .. } => self.place_safe(expr),
            _ if !has_ref => true,
            Expr::Ident(n) => match self.lookup_local(n) {
                Some((p, ty)) => self.is_ref_param_local(p, &ty),
                None => true,
            },
            Expr::Call { args, .. } => {
                let mut all = true;
                for a in args {
                    all &= self.frame_safe(&a.value)?;
                }
                all
            }
            Expr::MethodCall { receiver, args, .. } => {
                let mut all = if matches!(self.ty_of(receiver).unwrap_or(Ty::Unit), Ty::Ref(..)) { self.frame_safe(receiver)? } else { self.place_safe(receiver) };
                for a in args {
                    all &= self.frame_safe(&a.value)?;
                }
                all
            }
            _ => false,
        })
    }

    fn call_fn(&mut self, key: &str, display: &str, recv: Option<V<'ctx>>, args: &[Arg], call_addr: usize) -> R<V<'ctx>> {
        let (fv, params, ret) = {
            let i = &self.fns[key];
            (i.val, i.params.clone(), i.ret.clone())
        };
        let mut vals: Vec<BasicMetadataValueEnum> = Vec::new();
        if let Some(r) = recv {
            vals.push(r.into());
        }
        for v in self.resolve_args(display, &params, args)? {
            vals.push(v.into());
        }
        // Guaranteed self tail-call (Document 10 §6): re-bind the parameters and jump.
        // Never a silent ordinary call: either a jump, or a clear error.
        if key == self.cur_key && self.tail_calls.contains(&call_addr) && !self.dead {
            if self.tail_params.len() != vals.len() {
                return Err(CgErr(format!("internal: tail call of `{}` has {} argument(s) for {} parameter slot(s)", display, vals.len(), self.tail_params.len())));
            }
            for a in args {
                if !self.frame_safe(&a.value)? {
                    return Err(CgErr(format!(
                        "guaranteed tail call (Document 10 §6): the call to `{}` passes a reference to a local of the current function, which cannot outlive the jump back to the top of the function; pass a reference derived from a `borrow` parameter, or make the call a non-tail call",
                        display
                    )));
                }
            }
            // everything owned by this activation is dropped before the jump (the arguments were
            // already evaluated; those that moved a local left it all-zero)
            self.emit_frames_from(0)?;
            let cur_bb = self.builder.get_insert_block().unwrap();
            let slots = self.tail_params.clone();
            for (slot, v) in slots.iter().zip(vals.iter()) {
                let bv: V<'ctx> = (*v).try_into().map_err(|_| CgErr("internal: tail-call argument".into()))?;
                match slot {
                    TailSlot::Slot(p) => {
                        self.builder.build_store(*p, bv)?;
                    }
                    TailSlot::Phi(phi) => {
                        phi.add_incoming(&[(&bv, cur_bb)]);
                    }
                }
            }
            let target = self.tail_loop.unwrap();
            self.builder.build_unconditional_branch(target)?;
            self.terminate();
            return self.zero_of(&ret);
        }
        let ret_lt = if is_unit_like(&ret) { None } else { Some(self.llty(&ret)?) };
        let (vals, sret) = self.abi_args(&vals, ret_lt)?;
        let call = self.builder.build_call(fv, &vals, "")?;
        if ret == Ty::Never {
            self.builder.build_unreachable()?;
            self.terminate();
            return Ok(self.unit());
        }
        match self.abi_result(call, sret, ret_lt)? {
            Some(v) => Ok(v),
            None => Ok(self.unit()),
        }
    }

    fn find_method(&self, tystr: &str, name: &str) -> Option<String> {
        self.methods.get(&(tystr.to_string(), name.to_string())).and_then(|v| v.first().cloned())
    }

    fn method_call(&mut self, receiver: &Expr, name: &str, args: &[Arg], call_addr: usize) -> R<V<'ctx>> {
        let rty = self.ty_of(receiver)?;
        if let Ty::RawPtr(_, _) = strip_ref_ty(&rty) {
            return self.ptr_method(receiver, &rty, name, args);
        }
        {
            let mut b0 = rty.clone();
            while let Ty::Ref(_, i) = b0 {
                b0 = *i;
            }
            if let Some(item) = crate::types::generator_item(&b0) {
                if name == "next" && args.is_empty() {
                    let whole_ty = self.types.get(&call_addr).cloned().ok_or_else(|| CgErr("internal: the type checker recorded no type for a method call".into()))?;
                    return self.generator_next(receiver, &item, &whole_ty);
                }
                return unsupported(&format!("`Generator::{}` (iterator adapters such as `.take(n)` arrive with the library)", name), 16);
            }
            if let Some(item) = crate::types::join_handle_item(&b0) {
                if name == "join" && args.is_empty() {
                    return self.gen_join(receiver, &item);
                }
            }
            // `Sender<T>` / `Receiver<T>` (possibly behind a reference, `Box`, `Rc` or `Arc`)
            {
                let mut a0 = b0.clone();
                while let Ty::Generic(n, a) = &a0 {
                    if matches!(n.as_str(), "Box" | "Rc" | "Arc") && !a.is_empty() {
                        if let crate::types::GenericArg::Type(t) = &a[0] {
                            let mut t = t.clone();
                            while let Ty::Ref(_, i) = t {
                                t = *i;
                            }
                            a0 = t;
                            continue;
                        }
                    }
                    break;
                }
                if crate::channels::is_chan(&a0) && matches!(name, "send" | "trySend" | "recv" | "tryRecv" | "clone") {
                    let call_ty = self.types.get(&call_addr).cloned().ok_or_else(|| CgErr("internal: no type recorded for a channel call".into()))?;
                    return self.chan_method(receiver, &rty, name, args, &call_ty);
                }
            }
            if let Ty::Generic(gn, ga) = &b0 {
                if gn == "ActorRef" && name == "send" && args.len() == 1 {
                    if let Some(crate::types::GenericArg::Type(mt)) = ga.first() {
                        let mt = mt.clone();
                        return self.gen_actor_send(receiver, &args[0].value, &mt);
                    }
                }
            }
            // `Atomic<T>` (possibly behind a reference, `Box`, `Rc` or `Arc`)
            {
                let mut a0 = b0.clone();
                while let Ty::Generic(n, a) = &a0 {
                    if (matches!(n.as_str(), "Box" | "Rc" | "Arc") || crate::locks::is_guard_generic(n)) && !a.is_empty() {
                        if let crate::types::GenericArg::Type(t) = &a[0] {
                            let mut t = t.clone();
                            while let Ty::Ref(_, i) = t {
                                t = *i;
                            }
                            a0 = t;
                            continue;
                        }
                    }
                    break;
                }
                if let Ty::Generic(an, aa) = &a0 {
                    if an == "Atomic" && matches!(name, "load" | "store" | "swap" | "fetchAdd" | "fetchSub" | "fetchAnd" | "fetchOr" | "fetchXor" | "compareAndSwap") {
                        if let Some(crate::types::GenericArg::Type(et)) = aa.first() {
                            let et = et.clone();
                            return self.atomic_method(receiver, &rty, &et, name, args);
                        }
                    }
                }
            }
            // `Spinlock` / `Mutex<T>` / `RwLock<T>` (possibly behind a reference, `Box`, `Rc` or `Arc`)
            if matches!(name, "lock" | "tryLock" | "read" | "write" | "tryRead" | "tryWrite" | "acquire") {
                let mut a0 = b0.clone();
                while let Ty::Generic(n, a) = &a0 {
                    if matches!(n.as_str(), "Box" | "Rc" | "Arc") && !a.is_empty() {
                        if let crate::types::GenericArg::Type(t) = &a[0] {
                            let mut t = t.clone();
                            while let Ty::Ref(_, i) = t {
                                t = *i;
                            }
                            a0 = t;
                            continue;
                        }
                    }
                    break;
                }
                let is_lock = match &a0 {
                    Ty::Generic(n, _) => crate::locks::is_lock_generic(n),
                    Ty::Named(n) => n == "Spinlock",
                    _ => false,
                };
                if is_lock {
                    let call_ty = self.types.get(&call_addr).cloned().ok_or_else(|| CgErr("internal: no type recorded for a lock call".into()))?;
                    return self.lock_method(receiver, &rty, name, &call_ty);
                }
            }
            // `r.isOk()` / `r.isErr()` (Document 14 §2): the tag of a `Result`, without moving it
            if let Ty::ResultTy(..) = &b0 {
                if matches!(name, "isOk" | "isErr") && args.is_empty() {
                    let ptrt = self.context.ptr_type(AddressSpace::default());
                    let p = if matches!(rty, Ty::Ref(..)) {
                        let mut v = self.expr(receiver)?.into_pointer_value();
                        let mut cur = rty.clone();
                        while let Ty::Ref(_, i) = &cur {
                            cur = (**i).clone();
                            if matches!(cur, Ty::Ref(..)) {
                                v = self.builder.build_load(ptrt, v, "deref")?.into_pointer_value();
                            }
                        }
                        v
                    } else {
                        self.place_or_spill(receiver)?.0
                    };
                    let tag = self.enum_tag(&b0, p)?;
                    let want = if name == "isOk" { 0 } else { 1 };
                    let r = self.builder.build_int_compare(IntPredicate::EQ, tag, self.int_ty(32).const_int(want, false), "isres")?;
                    // a temporary result (`f().isOk()`) is dropped here
                    if !matches!(rty, Ty::Ref(..)) && !self.is_place_expr(receiver) && self.needs_drop(&b0) {
                        self.drop_in_place(p, &b0)?;
                    }
                    return Ok(r.into());
                }
            }
            if let Ty::Generic(gn, ga) = &b0 {
                if matches!(gn.as_str(), "Rc" | "Arc" | "Weak") && matches!(name, "clone" | "downgrade" | "upgrade") {
                    let whole_ty = self.types.get(&call_addr).cloned().ok_or_else(|| CgErr("internal: the type checker recorded no type for a method call".into()))?;
                    return self.rc_method(receiver, gn, ga, name, &whole_ty);
                }
            }
        }
        let mut base = rty.clone();
        let mut boxed = false;
        loop {
            match base {
                Ty::Ref(_, i) => base = *i,
                Ty::Generic(ref n, ref a) if (matches!(n.as_str(), "Box" | "Rc" | "Arc") || crate::locks::is_guard_generic(n)) && !a.is_empty() => {
                    boxed = true;
                    match &a[0] {
                        crate::types::GenericArg::Type(t) => base = t.clone(),
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        if let Ty::DynTrait(tr, targs, _) = &base {
            let (tr, targs) = (tr.clone(), targs.clone());
            return self.dyn_method_call(receiver, &rty, &tr, &targs, name, args);
        }
        let tystr = base.to_string();
        let mut found = self.find_method(&tystr, name);
        if let Some(label) = self.choices.get(&call_addr) {
            if let Some(k) = self.trait_impls.get(&(tystr.clone(), label.clone(), name.to_string())) {
                found = Some(k.clone());
            }
        }
        let Some(key) = found else {
            return Err(CgErr(format!("no method named `{}` found for type `{}` (standard-library methods arrive with the prelude in Phase 16)", name, tystr)));
        };
        let Some(kind) = self.fns[&key].self_kind else {
            return Err(CgErr(format!("`{}::{}` is an associated function without `self`: call it as `{}::{}(..)`", tystr, name, tystr, name)));
        };
        if key == self.cur_key && self.tail_calls.contains(&call_addr) && !self.dead {
            if let PMode::Ref(_) = kind {
                let safe = if matches!(rty, Ty::Ref(..)) { self.frame_safe(receiver)? } else { self.place_safe(receiver) };
                if !safe {
                    return Err(CgErr(format!(
                        "guaranteed tail call (Document 10 §6): the call to `{}::{}` borrows a local of the current function as `self`, which cannot outlive the jump back to the top of the function; call it on a value derived from a `borrow` parameter, or make the call a non-tail call",
                        tystr, name
                    )));
                }
            }
        }
        let recv: V<'ctx> = match kind {
            PMode::Ref(true) if self.through_shared(receiver) => {
                return Err(CgErr(format!("cannot call the `borrow mut self` method `{}::{}` through an `Rc`/`Arc`: it gives shared, immutable access (interior mutation needs `Atomic`/`Mutex`, Document 12/14)", tystr, name)));
            }
            PMode::Ref(_) if boxed => {
                // auto-deref through `Box<T>`: the receiver is the pointer to the content
                let (p, t) = self.place_or_spill(receiver)?;
                let mut t = t;
                let mut p = p;
                while let Ty::Ref(_, i) = &t {
                    let ptrt = self.context.ptr_type(AddressSpace::default());
                    p = self.builder.build_load(ptrt, p, "deref")?.into_pointer_value();
                    t = (**i).clone();
                }
                let (p, _) = self.peel_box_place(p, t)?;
                p.into()
            }
            _ if boxed => {
                return Err(CgErr(format!("cannot call the by-value method `{}::{}` through a `Box`: move the value out first with `*b`", tystr, name)));
            }
            PMode::Ref(_) => {
                if matches!(rty, Ty::Ref(..)) {
                    let mut v = self.expr(receiver)?;
                    let mut cur = rty.clone();
                    while let Ty::Ref(_, i) = &cur {
                        if matches!(**i, Ty::Ref(..)) {
                            let lt = self.llty(i)?;
                            v = self.builder.build_load(lt, v.into_pointer_value(), "deref")?;
                            cur = (**i).clone();
                        } else {
                            break;
                        }
                    }
                    v
                } else {
                    self.place_or_spill(receiver)?.0.into()
                }
            }
            _ => {
                if let Ty::Ref(_, inner) = &rty {
                    let p = self.expr(receiver)?.into_pointer_value();
                    self.load(p, inner)?
                } else {
                    self.expr_as(receiver, &base)?
                }
            }
        };
        let display = format!("{}::{}", tystr, name);
        self.call_fn(&key, &display, Some(recv), args, call_addr)
    }

    fn assign(&mut self, op: AssignOp, lhs: &Expr, rhs: &Expr) -> R<()> {
        let mut root = lhs;
        loop {
            match root {
                Expr::Paren(i) => root = i,
                Expr::Field { expr, .. } | Expr::Index { expr, .. } => root = expr,
                _ => break,
            }
        }
        if let Expr::Ident(n) = root {
            if self.lookup_local(n).is_none() && (self.statics.contains_key(n.as_str()) || self.consts.contains_key(n.as_str())) {
                return Err(CgErr(format!("cannot assign to the constant/static `{}` (statics are immutable; interior mutability needs `Atomic<T>`, `Mutex<T>` or `RwLock<T>`, Document 14)", n)));
            }
        }
        let is_volatile = {
            let mut l = lhs;
            while let Expr::Paren(i) = l {
                l = i;
            }
            matches!(l, Expr::Volatile(_))
        };
        if is_volatile && op != AssignOp::Eq {
            return Err(CgErr("compound assignment through `volatile` is not allowed; read and write explicitly (Document 23 §17.17)".into()));
        }
        let (p, lty) = self.place(lhs)?;
        if op == AssignOp::Eq {
            let rty = self.ty_of(rhs)?;
            let v = self.expr_as(rhs, &lty)?;
            if rty != Ty::Never {
                // the old value is dropped first (it may be all-zero: moved out earlier)
                if self.needs_drop(&lty) {
                    self.drop_in_place(p, &lty)?;
                }
                let st = self.builder.build_store(p, v)?;
                if is_volatile {
                    let lt = self.llty(&lty)?;
                    let _ = st.set_volatile(true);
                    let _ = st.set_alignment((self.td.get_abi_alignment(&lt) as u32).max(1));
                }
                if self.packed_ptrs.contains(&(p.as_value_ref() as usize)) {
                    let _ = st.set_alignment(1);
                }
            }
            return Ok(());
        }
        let bop = match op {
            AssignOp::PlusEq => BinaryOp::Add,
            AssignOp::MinusEq => BinaryOp::Sub,
            AssignOp::StarEq => BinaryOp::Mul,
            AssignOp::SlashEq => BinaryOp::Div,
            AssignOp::PercentEq => BinaryOp::Mod,
            AssignOp::AmpEq => BinaryOp::BitAnd,
            AssignOp::PipeEq => BinaryOp::BitOr,
            AssignOp::CaretEq => BinaryOp::BitXor,
            AssignOp::ShlEq => BinaryOp::Shl,
            AssignOp::ShrEq => BinaryOp::Shr,
            AssignOp::Eq => unreachable!(),
        };
        self.reject_literal_zero_divisor(bop, rhs, &lty)?;
        let r = self.expr_as(rhs, &lty)?;
        let cur = self.load(p, &lty)?;
        let nv = self.arith(bop, cur, r, &lty)?;
        let st = self.builder.build_store(p, nv)?;
        if self.packed_ptrs.contains(&(p.as_value_ref() as usize)) {
            let _ = st.set_alignment(1);
        }
        Ok(())
    }

    // ---- operators -------------------------------------------------------

    fn reject_literal_zero_divisor(&self, op: BinaryOp, rhs: &Expr, ty: &Ty) -> R<()> {
        if matches!(op, BinaryOp::Div | BinaryOp::Mod) && is_int(ty) {
            let mut r = rhs;
            while let Expr::Paren(i) = r {
                r = i;
            }
            if let Expr::Literal(Literal::Int(t)) = r {
                if parse_int_text(t, None) == Some(0) {
                    return Err(CgErr("division or remainder by the constant zero (Document 4 §1: a statically-detectable zero divisor is a compile error)".into()));
                }
            }
        }
        Ok(())
    }

    fn binary(&mut self, op: BinaryOp, lhs: &Expr, rhs: &Expr, res: &Ty) -> R<V<'ctx>> {
        match op {
            BinaryOp::AndAnd | BinaryOp::OrOr => {
                let slot = self.alloca(self.int_ty(1).into(), "sc")?;
                let l = self.expr_as(lhs, &Ty::Bool)?.into_int_value();
                self.builder.build_store(slot, l)?;
                let rhs_bb = self.new_block("sc_rhs");
                let end_bb = self.new_block("sc_end");
                if op == BinaryOp::AndAnd {
                    self.builder.build_conditional_branch(l, rhs_bb, end_bb)?;
                } else {
                    self.builder.build_conditional_branch(l, end_bb, rhs_bb)?;
                }
                self.position(rhs_bb);
                let r = self.expr_as(rhs, &Ty::Bool)?;
                self.builder.build_store(slot, r)?;
                self.builder.build_unconditional_branch(end_bb)?;
                self.position(end_bb);
                self.load(slot, &Ty::Bool)
            }
            BinaryOp::Coalesce => self.coalesce(lhs, rhs, res),
            _ => {
                let lt = self.ty_of(lhs)?;
                self.reject_literal_zero_divisor(op, rhs, &lt)?;
                let l = self.expr_as(lhs, &lt)?;
                let r = self.expr_as(rhs, &lt)?;
                match op {
                    BinaryOp::EqEq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::GtEq => self.compare(op, l, r, &lt),
                    _ => self.arith(op, l, r, &lt),
                }
            }
        }
    }

    fn coalesce(&mut self, lhs: &Expr, rhs: &Expr, res: &Ty) -> R<V<'ctx>> {
        let lty = self.ty_of(lhs)?;
        let lv = self.expr(lhs)?;
        let place = self.spill(lv, &lty)?;
        let (ok_idx, payload_ty) = match &lty {
            Ty::OptionTy(inner) => (0usize, (**inner).clone()),
            Ty::ResultTy(ok, _) => (0usize, (**ok).clone()),
            other => return Err(CgErr(format!("`??` needs an `Option` or `Result` on the left, found `{}`", other))),
        };
        let slot = if is_unit_like(res) { None } else { Some(self.alloca_ty(res, "coalesce")?) };
        let tag = self.enum_tag(&lty, place)?;
        let is_ok = self.builder.build_int_compare(IntPredicate::EQ, tag, self.int_ty(32).const_int(ok_idx as u64, false), "is_some")?;
        let some_bb = self.new_block("co_some");
        let none_bb = self.new_block("co_none");
        let end_bb = self.new_block("co_end");
        self.builder.build_conditional_branch(is_ok, some_bb, none_bb)?;
        self.position(some_bb);
        if let Some(s) = slot {
            let fp = self.payload_ptr(&lty, place, ok_idx, 0)?;
            let v = self.load(fp, &payload_ty)?;
            self.builder.build_store(s, v)?;
        }
        self.builder.build_unconditional_branch(end_bb)?;
        self.position(none_bb);
        let rty = self.ty_of(rhs)?;
        let rv = self.expr(rhs)?;
        if let (Some(s), true) = (slot, rty != Ty::Never) {
            self.builder.build_store(s, rv)?;
        }
        self.builder.build_unconditional_branch(end_bb)?;
        self.position(end_bb);
        match slot {
            Some(s) => self.load(s, res),
            None => Ok(self.unit()),
        }
    }

    fn checked_op(&mut self, base: &str, l: IntValue<'ctx>, r: IntValue<'ctx>, signed: bool, msg: &str) -> R<IntValue<'ctx>> {
        let name = format!("llvm.{}{}.with.overflow", if signed { "s" } else { "u" }, base);
        let intr = Intrinsic::find(&name).ok_or_else(|| CgErr(format!("internal: missing LLVM intrinsic {}", name)))?;
        let decl = intr.get_declaration(&self.module, &[l.get_type().into()]).ok_or_else(|| CgErr(format!("internal: cannot declare {}", name)))?;
        let call = self.builder.build_call(decl, &[l.into(), r.into()], "ovf")?;
        let ValueKind::Basic(agg) = call.try_as_basic_value() else { return Err(CgErr("internal: overflow intrinsic result".into())) };
        let agg = agg.into_struct_value();
        let res = self.builder.build_extract_value(agg, 0, "res")?.into_int_value();
        let flag = self.builder.build_extract_value(agg, 1, "flag")?.into_int_value();
        self.panic_if(flag, msg)?;
        Ok(res)
    }

    pub(super) fn arith(&mut self, op: BinaryOp, l: V<'ctx>, r: V<'ctx>, ty: &Ty) -> R<V<'ctx>> {
        if is_float(ty) {
            let (l, r) = (l.into_float_value(), r.into_float_value());
            return Ok(match op {
                BinaryOp::Add => self.builder.build_float_add(l, r, "")?.into(),
                BinaryOp::Sub => self.builder.build_float_sub(l, r, "")?.into(),
                BinaryOp::Mul => self.builder.build_float_mul(l, r, "")?.into(),
                BinaryOp::Div => self.builder.build_float_div(l, r, "")?.into(),
                BinaryOp::Mod => self.builder.build_float_rem(l, r, "")?.into(),
                BinaryOp::Pow => {
                    let name = if *ty == Ty::F32 { "llvm.pow" } else { "llvm.pow" };
                    let intr = Intrinsic::find(name).ok_or_else(|| CgErr("internal: missing llvm.pow".into()))?;
                    let decl = intr.get_declaration(&self.module, &[l.get_type().into()]).ok_or_else(|| CgErr("internal: cannot declare llvm.pow".into()))?;
                    let call = self.builder.build_call(decl, &[l.into(), r.into()], "pow")?;
                    let ValueKind::Basic(v) = call.try_as_basic_value() else { return Err(CgErr("internal: pow result".into())) };
                    v
                }
                _ => return Err(CgErr(format!("operator `{:?}` is not defined for `{}`", op, ty))),
            });
        }
        if !(is_int(ty) || *ty == Ty::Bool) {
            return Err(CgErr(format!("operator `{:?}` is not supported for type `{}` by codegen yet", op, ty)));
        }
        let (l, r) = (l.into_int_value(), r.into_int_value());
        let signed = is_signed(ty);
        let release = self.opts.release;
        if *ty == Ty::Bool && !matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor) {
            return Err(CgErr(format!("operator `{:?}` is not defined for `bool`", op)));
        }
        Ok(match op {
            BinaryOp::Add => {
                if release { self.builder.build_int_add(l, r, "")?.into() } else { self.checked_op("add", l, r, signed, "attempt to add with overflow")?.into() }
            }
            BinaryOp::Sub => {
                if release { self.builder.build_int_sub(l, r, "")?.into() } else { self.checked_op("sub", l, r, signed, "attempt to subtract with overflow")?.into() }
            }
            BinaryOp::Mul => {
                if release { self.builder.build_int_mul(l, r, "")?.into() } else { self.checked_op("mul", l, r, signed, "attempt to multiply with overflow")?.into() }
            }
            BinaryOp::Div | BinaryOp::Mod => {
                let is_div = op == BinaryOp::Div;
                let zero = l.get_type().const_zero();
                let z = self.builder.build_int_compare(IntPredicate::EQ, r, zero, "dz")?;
                self.panic_if(z, if is_div { "attempt to divide by zero" } else { "attempt to calculate the remainder with a divisor of zero" })?;
                if signed {
                    let bits = l.get_type().get_bit_width();
                    let min: IntValue = if bits > 64 { l.get_type().const_int_arbitrary_precision(&[0, 1u64 << 63]) } else { l.get_type().const_int(1u64 << (bits - 1), false) };
                    let minus1 = l.get_type().const_all_ones();
                    let is_min = self.builder.build_int_compare(IntPredicate::EQ, l, min, "ismin")?;
                    let is_m1 = self.builder.build_int_compare(IntPredicate::EQ, r, minus1, "ism1")?;
                    let both = self.builder.build_and(is_min, is_m1, "ovf")?;
                    self.panic_if(both, if is_div { "attempt to divide with overflow" } else { "attempt to calculate the remainder with overflow" })?;
                    if is_div { self.builder.build_int_signed_div(l, r, "")?.into() } else { self.builder.build_int_signed_rem(l, r, "")?.into() }
                } else if is_div {
                    self.builder.build_int_unsigned_div(l, r, "")?.into()
                } else {
                    self.builder.build_int_unsigned_rem(l, r, "")?.into()
                }
            }
            BinaryOp::BitAnd => self.builder.build_and(l, r, "")?.into(),
            BinaryOp::BitOr => self.builder.build_or(l, r, "")?.into(),
            BinaryOp::BitXor => self.builder.build_xor(l, r, "")?.into(),
            BinaryOp::Shl | BinaryOp::Shr => {
                let bits = l.get_type().get_bit_width();
                let amt = if release {
                    let mask = l.get_type().const_int((bits - 1) as u64, false);
                    self.builder.build_and(r, mask, "amt")?
                } else {
                    let limit = l.get_type().const_int(bits as u64, false);
                    let too_big = self.builder.build_int_compare(IntPredicate::UGE, r, limit, "shov")?;
                    self.panic_if(too_big, if op == BinaryOp::Shl { "attempt to shift left with overflow" } else { "attempt to shift right with overflow" })?;
                    r
                };
                if op == BinaryOp::Shl {
                    self.builder.build_left_shift(l, amt, "")?.into()
                } else {
                    self.builder.build_right_shift(l, amt, signed, "")?.into()
                }
            }
            BinaryOp::Pow => self.int_pow(l, r, ty)?,
            _ => return Err(CgErr(format!("internal: operator `{:?}` reached `arith`", op))),
        })
    }

    /// Integer `**` by square-and-multiply; uses the same overflow policy as `*`.
    fn int_pow(&mut self, base: IntValue<'ctx>, exp: IntValue<'ctx>, ty: &Ty) -> R<V<'ctx>> {
        let it = base.get_type();
        if is_signed(ty) {
            let neg = self.builder.build_int_compare(IntPredicate::SLT, exp, it.const_zero(), "negexp")?;
            self.panic_if(neg, "attempt to raise an integer to a negative power")?;
        }
        let lt: BasicTypeEnum = it.into();
        let res = self.alloca(lt, "pow_res")?;
        let b = self.alloca(lt, "pow_base")?;
        let ex = self.alloca(lt, "pow_exp")?;
        self.builder.build_store(res, it.const_int(1, false))?;
        self.builder.build_store(b, base)?;
        self.builder.build_store(ex, exp)?;
        let head = self.new_block("pow_head");
        let body = self.new_block("pow_body");
        let mulres = self.new_block("pow_mulres");
        let step = self.new_block("pow_step");
        let sq = self.new_block("pow_sq");
        let latch = self.new_block("pow_latch");
        let end = self.new_block("pow_end");
        self.builder.build_unconditional_branch(head)?;
        self.position(head);
        let e0 = self.builder.build_load(it, ex, "")?.into_int_value();
        let nz = self.builder.build_int_compare(IntPredicate::NE, e0, it.const_zero(), "")?;
        self.builder.build_conditional_branch(nz, body, end)?;
        self.position(body);
        let e1 = self.builder.build_load(it, ex, "")?.into_int_value();
        let low = self.builder.build_and(e1, it.const_int(1, false), "")?;
        let odd = self.builder.build_int_compare(IntPredicate::NE, low, it.const_zero(), "")?;
        self.builder.build_conditional_branch(odd, mulres, step)?;
        self.position(mulres);
        let cr = self.builder.build_load(it, res, "")?;
        let cb = self.builder.build_load(it, b, "")?;
        let nr = self.arith(BinaryOp::Mul, cr, cb, ty)?;
        self.builder.build_store(res, nr)?;
        self.builder.build_unconditional_branch(step)?;
        self.position(step);
        let e2 = self.builder.build_load(it, ex, "")?.into_int_value();
        let sh = self.builder.build_right_shift(e2, it.const_int(1, false), false, "")?;
        self.builder.build_store(ex, sh)?;
        let more = self.builder.build_int_compare(IntPredicate::NE, sh, it.const_zero(), "")?;
        self.builder.build_conditional_branch(more, sq, latch)?;
        self.position(sq);
        let cb2 = self.builder.build_load(it, b, "")?;
        let nb = self.arith(BinaryOp::Mul, cb2, cb2, ty)?;
        self.builder.build_store(b, nb)?;
        self.builder.build_unconditional_branch(latch)?;
        self.position(latch);
        self.builder.build_unconditional_branch(head)?;
        self.position(end);
        Ok(self.builder.build_load(it, res, "pow")?)
    }

    fn compare(&mut self, op: BinaryOp, l: V<'ctx>, r: V<'ctx>, ty: &Ty) -> R<V<'ctx>> {
        if is_float(ty) {
            let pred = match op {
                BinaryOp::EqEq => FloatPredicate::OEQ,
                BinaryOp::NotEq => FloatPredicate::UNE,
                BinaryOp::Lt => FloatPredicate::OLT,
                BinaryOp::Gt => FloatPredicate::OGT,
                BinaryOp::LtEq => FloatPredicate::OLE,
                _ => FloatPredicate::OGE,
            };
            return Ok(self.builder.build_float_compare(pred, l.into_float_value(), r.into_float_value(), "")?.into());
        }
        if is_int(ty) || matches!(ty, Ty::Bool | Ty::Char) {
            let s = is_signed(ty);
            let pred = match (op, s) {
                (BinaryOp::EqEq, _) => IntPredicate::EQ,
                (BinaryOp::NotEq, _) => IntPredicate::NE,
                (BinaryOp::Lt, true) => IntPredicate::SLT,
                (BinaryOp::Lt, false) => IntPredicate::ULT,
                (BinaryOp::Gt, true) => IntPredicate::SGT,
                (BinaryOp::Gt, false) => IntPredicate::UGT,
                (BinaryOp::LtEq, true) => IntPredicate::SLE,
                (BinaryOp::LtEq, false) => IntPredicate::ULE,
                (_, true) => IntPredicate::SGE,
                (_, false) => IntPredicate::UGE,
            };
            return Ok(self.builder.build_int_compare(pred, l.into_int_value(), r.into_int_value(), "")?.into());
        }
        if let Ty::RawPtr(..) = ty {
            // raw pointers compare by address (Document 23 §17.13); `Atomic<*mut T>` compares the same way
            let it = self.usize_ty();
            let (a, b) = (self.builder.build_ptr_to_int(l.into_pointer_value(), it, "pa")?, self.builder.build_ptr_to_int(r.into_pointer_value(), it, "pb")?);
            return self.compare(op, a.into(), b.into(), &Ty::Usize);
        }
        Err(CgErr(format!("comparing values of type `{}` is not yet supported by codegen — Phase 16", ty)))
    }

    fn unary(&mut self, op: UnaryOp, inner: &Expr, whole: &Expr) -> R<V<'ctx>> {
        let ty = self.ty_of(whole)?;
        match op {
            UnaryOp::Not => {
                let v = self.expr_as(inner, &Ty::Bool)?.into_int_value();
                Ok(self.builder.build_not(v, "")?.into())
            }
            UnaryOp::BitNot => {
                let v = self.expr_as(inner, &ty)?;
                if !(is_int(&ty) || ty == Ty::Bool) {
                    return Err(CgErr(format!("`~` is not defined for `{}`", ty)));
                }
                Ok(self.builder.build_not(v.into_int_value(), "")?.into())
            }
            UnaryOp::Neg => {
                // `-5`, `-128i8`: fold into the literal so the magnitude check is exact.
                let mut lit = inner;
                while let Expr::Paren(i) = lit {
                    lit = i;
                }
                if let Expr::Literal(l @ (Literal::Int(_) | Literal::IntHex(_) | Literal::IntOct(_) | Literal::IntBin(_) | Literal::Float(_))) = lit {
                    return self.literal(l, &ty, true);
                }
                let v = self.expr_as(inner, &ty)?;
                if is_float(&ty) {
                    return Ok(self.builder.build_float_neg(v.into_float_value(), "")?.into());
                }
                if !is_signed(&ty) {
                    return Err(CgErr(format!("unary `-` cannot be applied to the unsigned type `{}`", ty)));
                }
                let it = v.into_int_value();
                if self.opts.release {
                    Ok(self.builder.build_int_neg(it, "")?.into())
                } else {
                    Ok(self.checked_op("sub", it.get_type().const_zero(), it, true, "attempt to negate with overflow")?.into())
                }
            }
        }
    }

    fn cast(&mut self, v: V<'ctx>, from: &Ty, to: &Ty) -> R<V<'ctx>> {
        if from == to {
            return Ok(v);
        }
        let to_lt = self.llty(to)?;
        let from_intlike = is_int(from) || matches!(from, Ty::Bool | Ty::Char);
        if from_intlike && is_int(to) {
            let (iv, dt) = (v.into_int_value(), to_lt.into_int_type());
            let (fb, tb) = (iv.get_type().get_bit_width(), dt.get_bit_width());
            let signed_src = is_signed(from);
            return Ok(if fb == tb {
                v
            } else if fb > tb {
                self.builder.build_int_truncate(iv, dt, "")?.into()
            } else if signed_src {
                self.builder.build_int_s_extend(iv, dt, "")?.into()
            } else {
                self.builder.build_int_z_extend(iv, dt, "")?.into()
            });
        }
        match (from, to) {
            (Ty::RawPtr(..), Ty::RawPtr(..)) | (Ty::Ref(..), Ty::RawPtr(..)) => return Ok(v),
            (Ty::RawPtr(..), t) if matches!(t, Ty::Usize | Ty::Isize) => {
                return Ok(self.builder.build_ptr_to_int(v.into_pointer_value(), to_lt.into_int_type(), "p2i")?.into());
            }
            (f, Ty::RawPtr(..)) if matches!(f, Ty::Usize | Ty::Isize) => {
                return Ok(self.builder.build_int_to_ptr(v.into_int_value(), to_lt.into_pointer_type(), "i2p")?.into());
            }
            _ => {}
        }
        if is_int(from) && is_float(to) {
            let (iv, ft) = (v.into_int_value(), to_lt.into_float_type());
            return Ok(if is_signed(from) { self.builder.build_signed_int_to_float(iv, ft, "")?.into() } else { self.builder.build_unsigned_int_to_float(iv, ft, "")?.into() });
        }
        if is_float(from) && is_int(to) {
            let name = if is_signed(to) { "llvm.fptosi.sat" } else { "llvm.fptoui.sat" };
            let intr = Intrinsic::find(name).ok_or_else(|| CgErr("internal: missing saturating float->int intrinsic".into()))?;
            let decl = intr.get_declaration(&self.module, &[to_lt, v.get_type()]).ok_or_else(|| CgErr("internal: cannot declare saturating cast".into()))?;
            let call = self.builder.build_call(decl, &[v.into()], "cast")?;
            let ValueKind::Basic(r) = call.try_as_basic_value() else { return Err(CgErr("internal: cast result".into())) };
            return Ok(r);
        }
        if is_float(from) && is_float(to) {
            return Ok(self.builder.build_float_cast(v.into_float_value(), to_lt.into_float_type(), "")?.into());
        }
        if matches!(from, Ty::Bool) && is_int(to) {
            return Ok(self.builder.build_int_z_extend(v.into_int_value(), to_lt.into_int_type(), "")?.into());
        }
        if *from == Ty::U8 && *to == Ty::Char {
            return Ok(self.builder.build_int_z_extend(v.into_int_value(), to_lt.into_int_type(), "")?.into());
        }
        if let (Ty::Named(n), true) = (from, is_int(to)) {
            if self.enums.get(n).map(|vs| vs.iter().all(|(_, f)| f.is_empty())).unwrap_or(false) {
                let place = self.spill(v, from)?;
                let tag = self.enum_tag(from, place)?;
                return self.cast(tag.into(), &Ty::U32, to);
            }
        }
        Err(CgErr(format!("casting `{}` to `{}` with `as` is not supported", from, to)))
    }


    // ---- constant folding (static initializers) --------------------------------

    fn int_bits(&self, ty: &Ty) -> u32 {
        match ty {
            Ty::I8 | Ty::U8 => 8,
            Ty::I16 | Ty::U16 => 16,
            Ty::I32 | Ty::U32 | Ty::Char => 32,
            Ty::I64 | Ty::U64 => 64,
            Ty::I128 | Ty::U128 => 128,
            Ty::Isize | Ty::Usize => self.ptr_bits(),
            _ => 0,
        }
    }

    fn cv_fits(&self, ty: &Ty, v: i128) -> bool {
        let bits = self.int_bits(ty);
        if bits == 0 {
            return false;
        }
        if is_signed(ty) {
            bits == 128 || (v >= -(1i128 << (bits - 1)) && v < (1i128 << (bits - 1)))
        } else {
            v >= 0 && (bits >= 127 || v < (1i128 << bits))
        }
    }

    /// Wraps `v` to the range of the integer type `ty` (the `as` cast semantics).
    fn cv_wrap(&self, ty: &Ty, v: i128) -> i128 {
        let bits = self.int_bits(ty);
        if bits >= 128 || bits == 0 {
            return v;
        }
        let m = (v as u128) & ((1u128 << bits) - 1);
        if is_signed(ty) && m >> (bits - 1) == 1 {
            (m as i128) - (1i128 << bits)
        } else {
            m as i128
        }
    }

    /// Folds a constant scalar expression (Phase 11b-1: `static` initializers
    /// may use constant arithmetic and comparisons of literals and consts).
    /// `Ok(None)` means "not a foldable constant"; `Err` is a genuine error
    /// (constant overflow, division by zero).
    pub(super) fn fold(&mut self, e: &Expr) -> R<Option<ConstVal>> {
        self.const_depth += 1;
        if self.const_depth > 64 {
            self.const_depth -= 1;
            return Err(CgErr("constants refer to each other in a cycle".into()));
        }
        let r = self.fold_inner(e);
        self.const_depth -= 1;
        r
    }

    fn fold_inner(&mut self, e: &Expr) -> R<Option<ConstVal>> {
        match e {
            Expr::Paren(i) => self.fold(i),
            Expr::Literal(l) => Ok(match l {
                Literal::Int(t) => parse_int_text(t, None).and_then(|v| i128::try_from(v).ok()).map(ConstVal::I),
                Literal::IntHex(t) => parse_int_text(t, Some(("0x", 16))).and_then(|v| i128::try_from(v).ok()).map(ConstVal::I),
                Literal::IntOct(t) => parse_int_text(t, Some(("0o", 8))).and_then(|v| i128::try_from(v).ok()).map(ConstVal::I),
                Literal::IntBin(t) => parse_int_text(t, Some(("0b", 2))).and_then(|v| i128::try_from(v).ok()).map(ConstVal::I),
                Literal::Float(t) => {
                    let b: String = t.chars().filter(|c| *c != '_').collect();
                    b.trim_end_matches("f32").trim_end_matches("f64").parse::<f64>().ok().map(ConstVal::F)
                }
                Literal::Bool(b) => Some(ConstVal::B(*b)),
                Literal::Char(t) => {
                    let inner = t.strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
                    inner.and_then(|i| unescape_char(&mut i.chars().peekable())).map(|c| ConstVal::I(c as i128))
                }
                _ => None,
            }),
            Expr::Ident(n) => match self.consts.get(n.as_str()).cloned() {
                Some((ce, _)) => self.fold(ce),
                None => Ok(None),
            },
            Expr::Unary { op, expr } => {
                let ty = self.ty_of(e)?;
                let Some(v) = self.fold(expr)? else { return Ok(None) };
                Ok(match (op, v) {
                    (UnaryOp::Neg, ConstVal::I(i)) => {
                        let r = i.checked_neg().ok_or_else(|| CgErr("constant negation overflows".into()))?;
                        if !self.cv_fits(&ty, r) {
                            return Err(CgErr(format!("constant `-{}` overflows `{}`", i, ty)));
                        }
                        Some(ConstVal::I(r))
                    }
                    (UnaryOp::Neg, ConstVal::F(f)) => Some(ConstVal::F(-f)),
                    (UnaryOp::Not, ConstVal::B(b)) => Some(ConstVal::B(!b)),
                    (UnaryOp::BitNot, ConstVal::I(i)) => Some(ConstVal::I(self.cv_wrap(&ty, !i))),
                    _ => None,
                })
            }
            Expr::Cast { expr, .. } => {
                let to = self.ty_of(e)?;
                let from = self.ty_of(expr)?;
                let Some(v) = self.fold(expr)? else { return Ok(None) };
                Ok(match (v, is_int(&to) || to == Ty::Char, is_float(&to)) {
                    (ConstVal::I(i), true, _) => Some(ConstVal::I(self.cv_wrap(&to, i))),
                    (ConstVal::I(i), _, true) => Some(ConstVal::F(i as f64)),
                    (ConstVal::B(b), true, _) => Some(ConstVal::I(b as i128)),
                    (ConstVal::F(f), true, _) if is_int(&to) => {
                        let _ = from;
                        let bits = self.int_bits(&to);
                        let (lo, hi) = if is_signed(&to) { (-(2f64.powi(bits as i32 - 1)), 2f64.powi(bits as i32 - 1) - 1.0) } else { (0.0, 2f64.powi(bits.min(127) as i32) - 1.0) };
                        Some(ConstVal::I(if f.is_nan() { 0 } else { f.clamp(lo, hi) as i128 }))
                    }
                    (ConstVal::F(f), _, true) => Some(ConstVal::F(if to == Ty::F32 { (f as f32) as f64 } else { f })),
                    _ => None,
                })
            }
            Expr::Binary { op, lhs, rhs } => {
                let lt = self.ty_of(lhs)?;
                let Some(a) = self.fold(lhs)? else { return Ok(None) };
                let Some(b) = self.fold(rhs)? else { return Ok(None) };
                let ovf = |what: &str| CgErr(format!("constant {} overflows `{}`", what, lt));
                Ok(match (a, b) {
                    (ConstVal::I(x), ConstVal::I(y)) => {
                        let arith = |r: Option<i128>, what: &str| -> R<Option<ConstVal>> {
                            let v = r.ok_or_else(|| ovf(what))?;
                            if !self.cv_fits(&lt, v) {
                                return Err(ovf(what));
                            }
                            Ok(Some(ConstVal::I(v)))
                        };
                        match op {
                            BinaryOp::Add => return arith(x.checked_add(y), "addition"),
                            BinaryOp::Sub => return arith(x.checked_sub(y), "subtraction"),
                            BinaryOp::Mul => return arith(x.checked_mul(y), "multiplication"),
                            BinaryOp::Div | BinaryOp::Mod => {
                                if y == 0 {
                                    return Err(CgErr("division or remainder by zero in a constant expression".into()));
                                }
                                return arith(if *op == BinaryOp::Div { x.checked_div(y) } else { x.checked_rem(y) }, "division");
                            }
                            BinaryOp::BitAnd => Some(ConstVal::I(x & y)),
                            BinaryOp::BitOr => Some(ConstVal::I(x | y)),
                            BinaryOp::BitXor => Some(ConstVal::I(x ^ y)),
                            BinaryOp::Shl | BinaryOp::Shr => {
                                let bits = self.int_bits(&lt) as i128;
                                if y < 0 || y >= bits {
                                    return Err(CgErr("shift amount out of range in a constant expression".into()));
                                }
                                if *op == BinaryOp::Shl {
                                    return arith(Some(self.cv_wrap(&lt, ((x as u128) << y) as i128)), "shift").map(|o| o);
                                }
                                Some(ConstVal::I(x >> y))
                            }
                            BinaryOp::Pow => {
                                if y < 0 {
                                    return Err(CgErr("negative exponent in a constant expression".into()));
                                }
                                return arith(u32::try_from(y).ok().and_then(|p| x.checked_pow(p)), "exponentiation");
                            }
                            BinaryOp::EqEq => Some(ConstVal::B(x == y)),
                            BinaryOp::NotEq => Some(ConstVal::B(x != y)),
                            BinaryOp::Lt => Some(ConstVal::B(x < y)),
                            BinaryOp::Gt => Some(ConstVal::B(x > y)),
                            BinaryOp::LtEq => Some(ConstVal::B(x <= y)),
                            BinaryOp::GtEq => Some(ConstVal::B(x >= y)),
                            _ => None,
                        }
                    }
                    (ConstVal::F(x), ConstVal::F(y)) => {
                        let round = |r: f64| if lt == Ty::F32 { (r as f32) as f64 } else { r };
                        match op {
                            BinaryOp::Add => Some(ConstVal::F(round(x + y))),
                            BinaryOp::Sub => Some(ConstVal::F(round(x - y))),
                            BinaryOp::Mul => Some(ConstVal::F(round(x * y))),
                            BinaryOp::Div => Some(ConstVal::F(round(x / y))),
                            BinaryOp::EqEq => Some(ConstVal::B(x == y)),
                            BinaryOp::NotEq => Some(ConstVal::B(x != y)),
                            BinaryOp::Lt => Some(ConstVal::B(x < y)),
                            BinaryOp::Gt => Some(ConstVal::B(x > y)),
                            BinaryOp::LtEq => Some(ConstVal::B(x <= y)),
                            BinaryOp::GtEq => Some(ConstVal::B(x >= y)),
                            _ => None,
                        }
                    }
                    (ConstVal::B(x), ConstVal::B(y)) => match op {
                        BinaryOp::AndAnd | BinaryOp::BitAnd => Some(ConstVal::B(x && y)),
                        BinaryOp::OrOr | BinaryOp::BitOr => Some(ConstVal::B(x || y)),
                        BinaryOp::BitXor | BinaryOp::NotEq => Some(ConstVal::B(x != y)),
                        BinaryOp::EqEq => Some(ConstVal::B(x == y)),
                        _ => None,
                    },
                    _ => None,
                })
            }
            _ => Ok(None),
        }
    }

    pub(super) fn cv_to_value(&mut self, cv: ConstVal, ty: &Ty) -> R<V<'ctx>> {
        match cv {
            ConstVal::I(v) if is_int(ty) => {
                if v < 0 { self.int_const(ty, v.unsigned_abs(), true) } else { self.int_const(ty, v as u128, false) }
            }
            ConstVal::I(v) if *ty == Ty::Char => Ok(self.int_ty(32).const_int(v as u64, false).into()),
            ConstVal::I(v) if is_float(ty) => Ok(self.llty(ty)?.into_float_type().const_float(v as f64).into()),
            ConstVal::F(f) if is_float(ty) => Ok(self.llty(ty)?.into_float_type().const_float(f).into()),
            ConstVal::B(b) if *ty == Ty::Bool => Ok(self.int_ty(1).const_int(b as u64, false).into()),
            _ => Err(CgErr(format!("a constant of this kind cannot have type `{}`", ty))),
        }
    }

    // ---- control flow ------------------------------------------------------

    fn gen_if(&mut self, i: &IfExpr, ty: &Ty) -> R<V<'ctx>> {
        let slot = if is_unit_like(ty) { None } else { Some(self.alloca_ty(ty, "if")?) };
        let cond = self.expr_as(&i.cond, &Ty::Bool)?.into_int_value();
        let then_bb = self.new_block("then");
        let end_bb = self.new_block("endif");
        let else_bb = if i.else_branch.is_some() { self.new_block("else") } else { end_bb };
        self.builder.build_conditional_branch(cond, then_bb, else_bb)?;
        self.position(then_bb);
        let (tv, tty) = self.gen_block(&i.then_block)?;
        if let (Some(s), true) = (slot, tty != Ty::Never) {
            self.builder.build_store(s, tv)?;
        }
        self.builder.build_unconditional_branch(end_bb)?;
        match &i.else_branch {
            Some(ElseBranch::Block(b)) => {
                self.position(else_bb);
                let (ev, ety) = self.gen_block(b)?;
                if let (Some(s), true) = (slot, ety != Ty::Never) {
                    self.builder.build_store(s, ev)?;
                }
                self.builder.build_unconditional_branch(end_bb)?;
            }
            Some(ElseBranch::If(inner)) => {
                self.position(else_bb);
                let ev = self.gen_if(inner, ty)?;
                if let Some(s) = slot {
                    self.builder.build_store(s, ev)?;
                }
                self.builder.build_unconditional_branch(end_bb)?;
            }
            None => {}
        }
        self.position(end_bb);
        match slot {
            Some(s) => self.load(s, ty),
            None => Ok(self.unit()),
        }
    }

    fn gen_loop(&mut self, l: &LoopExpr, ty: &Ty) -> R<V<'ctx>> {
        match l {
            LoopExpr::Loop { label, body } => {
                let result = if is_unit_like(ty) { None } else { Some((self.alloca_ty(ty, "loop_res")?, ty.clone())) };
                let head = self.new_block("loop");
                let end = self.new_block("loop_end");
                self.builder.build_unconditional_branch(head)?;
                self.position(head);
                self.loops.push(LoopCtx { label: label.clone(), break_bb: end, continue_bb: head, result: result.clone(), frames: self.drop_frames.len() });
                let r = self.gen_block(body);
                self.loops.pop();
                r?;
                self.builder.build_unconditional_branch(head)?;
                self.position(end);
                match result {
                    Some((s, t)) => self.load(s, &t),
                    None => Ok(self.unit()),
                }
            }
            LoopExpr::While { label, cond, body } => {
                let head = self.new_block("while");
                let body_bb = self.new_block("while_body");
                let end = self.new_block("while_end");
                self.builder.build_unconditional_branch(head)?;
                self.position(head);
                self.push_frame(false);
                let c = self.expr_as(cond, &Ty::Bool)?.into_int_value();
                self.pop_frame(true)?;
                self.builder.build_conditional_branch(c, body_bb, end)?;
                self.position(body_bb);
                self.loops.push(LoopCtx { label: label.clone(), break_bb: end, continue_bb: head, result: None, frames: self.drop_frames.len() });
                let r = self.gen_block(body);
                self.loops.pop();
                r?;
                self.builder.build_unconditional_branch(head)?;
                self.position(end);
                Ok(self.unit())
            }
            LoopExpr::DoWhile { body, cond } => {
                let body_bb = self.new_block("do");
                let cond_bb = self.new_block("do_cond");
                let end = self.new_block("do_end");
                self.builder.build_unconditional_branch(body_bb)?;
                self.position(body_bb);
                self.loops.push(LoopCtx { label: None, break_bb: end, continue_bb: cond_bb, result: None, frames: self.drop_frames.len() });
                let r = self.gen_block(body);
                self.loops.pop();
                r?;
                self.builder.build_unconditional_branch(cond_bb)?;
                self.position(cond_bb);
                self.push_frame(false);
                let c = self.expr_as(cond, &Ty::Bool)?.into_int_value();
                self.pop_frame(true)?;
                self.builder.build_conditional_branch(c, body_bb, end)?;
                self.position(end);
                Ok(self.unit())
            }
            LoopExpr::For { label, pattern, iter, body } => self.gen_for(label, pattern, iter, body),
        }
    }

    /// `for i in lo..hi` / `lo..=hi` (Document 9 §3.3). Other iterables need
    /// the `Iterable` trait (Phase 16).
    fn gen_for(&mut self, label: &Option<String>, pattern: &Pattern, iter: &Expr, body: &Block) -> R<V<'ctx>> {
        let mut it = iter;
        while let Expr::Paren(i) = it {
            it = i;
        }
        if let Some(item) = self.ty_of(it).ok().and_then(|t| crate::types::generator_item(&t)) {
            return self.gen_for_generator(label, pattern, it, body, &item);
        }
        if let Expr::MethodCall { receiver, name, .. } = it {
            if self.ty_of(receiver).ok().and_then(|t| crate::types::generator_item(&t)).is_some() {
                return unsupported(&format!("`Generator::{}` (iterator adapters such as `.take(n)` arrive with the library)", name), 16);
            }
        }
        let Expr::Range { lo, hi, inclusive } = it else {
            return unsupported("`for` over anything but an integer range (needs the `Iterable` trait)", 16);
        };
        let ity = self.ty_of(lo)?;
        if !is_int(&ity) {
            return Err(CgErr(format!("`for` over a range of `{}` is not supported (integer ranges only)", ity)));
        }
        let lt = self.llty(&ity)?.into_int_type();
        let signed = is_signed(&ity);
        let lo_v = self.expr_as(lo, &ity)?;
        let hi_v = self.expr_as(hi, &ity)?;
        let cur = self.alloca(lt.into(), "for_i")?;
        let hi_slot = self.alloca(lt.into(), "for_hi")?;
        self.builder.build_store(cur, lo_v)?;
        self.builder.build_store(hi_slot, hi_v)?;
        let head = self.new_block("for");
        let body_bb = self.new_block("for_body");
        let step = self.new_block("for_step");
        let end = self.new_block("for_end");
        self.builder.build_unconditional_branch(head)?;
        self.position(head);
        let i = self.builder.build_load(lt, cur, "i")?.into_int_value();
        let h = self.builder.build_load(lt, hi_slot, "hi")?.into_int_value();
        let pred = match (inclusive, signed) {
            (false, true) => IntPredicate::SLT,
            (false, false) => IntPredicate::ULT,
            (true, true) => IntPredicate::SLE,
            (true, false) => IntPredicate::ULE,
        };
        let go = self.builder.build_int_compare(pred, i, h, "go")?;
        self.builder.build_conditional_branch(go, body_bb, end)?;
        self.position(body_bb);
        self.locals.push(HashMap::new());
        match pattern {
            Pattern::Ident(n) | Pattern::Mut(n) => {
                let slot = self.declare_local(n, &ity)?;
                self.builder.build_store(slot, i)?;
            }
            Pattern::Wildcard => {}
            _ => return unsupported("destructuring patterns in `for`", 16),
        }
        self.loops.push(LoopCtx { label: label.clone(), break_bb: end, continue_bb: step, result: None, frames: self.drop_frames.len() });
        let r = self.gen_block(body);
        self.loops.pop();
        self.locals.pop();
        r?;
        self.builder.build_unconditional_branch(step)?;
        self.position(step);
        let i2 = self.builder.build_load(lt, cur, "i")?.into_int_value();
        if *inclusive {
            // Stop BEFORE incrementing past the bound: `0..=255u8` must not wrap.
            let h2 = self.builder.build_load(lt, hi_slot, "hi")?.into_int_value();
            let at_end = self.builder.build_int_compare(IntPredicate::EQ, i2, h2, "last")?;
            let inc_bb = self.new_block("for_inc");
            self.builder.build_conditional_branch(at_end, end, inc_bb)?;
            self.position(inc_bb);
        }
        let next = self.builder.build_int_add(i2, lt.const_int(1, false), "next")?;
        self.builder.build_store(cur, next)?;
        self.builder.build_unconditional_branch(head)?;
        self.position(end);
        Ok(self.unit())
    }

    /// `for x in <generator>`: the generator is moved into a hidden slot owned by the loop (dropped
    /// when the loop ends, however it ends), each iteration resumes it and moves the item out.
    fn gen_for_generator(&mut self, label: &Option<String>, pattern: &Pattern, iter: &Expr, body: &Block, item: &Ty) -> R<V<'ctx>> {
        let gty = self.ty_of(iter)?;
        let ptrt = self.context.ptr_type(AddressSpace::default());
        self.push_scope();
        let v = self.expr(iter)?;
        let slot = self.declare_local("$for_gen", &gty)?;
        self.builder.build_store(slot, v)?;
        let (head, body_bb, end) = (self.new_block("gfor"), self.new_block("gfor_body"), self.new_block("gfor_end"));
        self.builder.build_unconditional_branch(head)?;
        self.position(head);
        let hdl = self.builder.build_load(ptrt, slot, "hdl")?.into_pointer_value();
        let (has, pp) = self.gen_poll(hdl, item)?;
        self.builder.build_conditional_branch(has, body_bb, end)?;
        self.position(body_bb);
        let frames = self.drop_frames.len();
        self.push_scope();
        let val = self.load(pp, item)?;
        let bound: R<()> = (|| {
            match pattern {
                Pattern::Ident(n) | Pattern::Mut(n) => {
                    let s = self.declare_local(n, item)?;
                    self.builder.build_store(s, val)?;
                }
                Pattern::Wildcard => {
                    self.spill_owned(val, item)?;
                }
                other => {
                    let tmp = self.spill_owned(val, item)?;
                    let mut binds = Vec::new();
                    self.pat_test(other, tmp, item, &mut binds, false)?;
                    let pending = self.materialize(binds)?;
                    self.commit_binds(pending)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = bound {
            self.pop_scope(false)?;
            self.pop_scope(false)?;
            return Err(e);
        }
        self.loops.push(LoopCtx { label: label.clone(), break_bb: end, continue_bb: head, result: None, frames });
        let r = self.gen_block(body);
        self.loops.pop();
        let ok = r.is_ok();
        self.pop_scope(ok)?;
        if let Err(e) = r {
            self.pop_scope(false)?;
            return Err(e);
        }
        self.builder.build_unconditional_branch(head)?;
        self.position(end);
        self.pop_scope(true)?;
        Ok(self.unit())
    }

    // ---- patterns / match -----------------------------------------------------

    fn irrefutable(&self, p: &Pattern, ty: &Ty) -> bool {
        match p {
            Pattern::Wildcard | Pattern::Mut(_) => true,
            Pattern::Ident(n) => !n.contains("::") && self.variant_index(n, ty).map(|i| self.variants_of(ty).map(|v| !v[i].1.is_empty()).unwrap_or(false)).unwrap_or(true),
            Pattern::Tuple(subs) => match ty {
                Ty::Tuple(ts) if ts.len() == subs.len() => subs.iter().zip(ts.iter()).all(|(p, t)| self.irrefutable(p, t)),
                _ => false,
            },
            _ => false,
        }
    }

    fn sw_kind(&self, p: &Pattern, sty: &Ty) -> Option<SwKind> {
        let scalar = is_int(sty) || matches!(sty, Ty::Bool | Ty::Char);
        match p {
            Pattern::Wildcard | Pattern::Mut(_) => Some(SwKind::CatchAll),
            Pattern::Ident(n) => match self.variant_index(n, sty) {
                Some(i) if self.variants_of(sty).map(|v| v[i].1.is_empty()).unwrap_or(false) => Some(SwKind::Const(i as u64)),
                _ if !n.contains("::") => Some(SwKind::CatchAll),
                _ => None,
            },
            Pattern::Literal(l) if scalar => match l {
                Literal::Int(t) => parse_int_text(t, None).filter(|v| *v <= u64::MAX as u128).map(|v| SwKind::Const(v as u64)),
                Literal::IntHex(t) => parse_int_text(t, Some(("0x", 16))).filter(|v| *v <= u64::MAX as u128).map(|v| SwKind::Const(v as u64)),
                Literal::IntOct(t) => parse_int_text(t, Some(("0o", 8))).filter(|v| *v <= u64::MAX as u128).map(|v| SwKind::Const(v as u64)),
                Literal::IntBin(t) => parse_int_text(t, Some(("0b", 2))).filter(|v| *v <= u64::MAX as u128).map(|v| SwKind::Const(v as u64)),
                Literal::Bool(b) => Some(SwKind::Const(*b as u64)),
                Literal::Char(t) => {
                    let inner = t.strip_prefix('\'')?.strip_suffix('\'')?;
                    let mut it = inner.chars().peekable();
                    unescape_char(&mut it).map(|c| SwKind::Const(c as u64))
                }
                _ => None,
            },
            Pattern::TupleStruct(name, subs) => {
                let variants = self.variants_of(sty)?;
                let i = self.variant_index(name, sty)?;
                let ftys = &variants[i].1;
                if ftys.len() == subs.len() && subs.iter().zip(ftys.iter()).all(|(p, t)| self.irrefutable(p, t)) {
                    Some(SwKind::Const(i as u64))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn switchable(&self, arms: &[MatchArm], sty: &Ty) -> bool {
        let scalar = is_int(sty) || matches!(sty, Ty::Bool | Ty::Char);
        if !(scalar || self.variants_of(sty).is_some()) {
            return false;
        }
        if scalar && matches!(sty, Ty::I128 | Ty::U128) {
            return false;
        }
        arms.iter().all(|a| {
            let flat = flatten_patterns(&a.patterns);
            a.guard.is_none()
                && flat.iter().all(|p| self.sw_kind(p, sty).is_some())
                && (flat.len() == 1 || !flat.iter().any(|p| self.pattern_really_binds(p, sty)))
        })
    }

    /// Does this pattern introduce a variable (as opposed to naming a unit variant)?
    fn pattern_really_binds(&self, p: &Pattern, ty: &Ty) -> bool {
        match p {
            Pattern::Mut(_) => true,
            Pattern::Ident(n) => !n.contains("::") && self.variant_index(n, ty).is_none(),
            Pattern::Tuple(s) => match ty {
                Ty::Tuple(ts) => s.iter().zip(ts.iter()).any(|(p, t)| self.pattern_really_binds(p, t)),
                _ => true,
            },
            Pattern::TupleStruct(name, subs) => {
                let Some(variants) = self.variants_of(ty) else {
                    return subs.iter().any(|p| pattern_binds(p));
                };
                match self.variant_index(name, ty) {
                    Some(i) => subs.iter().zip(variants[i].1.iter()).any(|(p, t)| self.pattern_really_binds(p, t)),
                    None => true,
                }
            }
            Pattern::Or(alts) => alts.iter().any(|a| self.pattern_really_binds(a, ty)),
            _ => false,
        }
    }

    /// Tests `pat` against the value stored at `place`; collects variable
    /// bindings. With `test == false` it only collects bindings (the caller
    /// already knows the pattern matches).
    pub(super) fn pat_test(&mut self, pat: &Pattern, place: PointerValue<'ctx>, ty: &Ty, binds: &mut Vec<Bind<'ctx>>, test: bool) -> R<IntValue<'ctx>> {
        let t = self.int_ty(1).const_int(1, false);
        match pat {
            Pattern::Wildcard => Ok(t),
            Pattern::Mut(n) => {
                binds.push(Bind { name: n.clone(), ptr: place, ty: ty.clone() });
                Ok(t)
            }
            Pattern::Ident(n) => {
                if let Some(i) = self.variant_index(n, ty) {
                    if self.variants_of(ty).map(|v| v[i].1.is_empty()).unwrap_or(false) {
                        return if test { self.tag_is(ty, place, i) } else { Ok(t) };
                    }
                }
                if n.contains("::") {
                    return Err(CgErr(format!("unknown pattern `{}` for type `{}`", n, ty)));
                }
                binds.push(Bind { name: n.clone(), ptr: place, ty: ty.clone() });
                Ok(t)
            }
            Pattern::Literal(l) => {
                if !test {
                    return Ok(t);
                }
                let v = self.load(place, ty)?;
                let lit = match l {
                    Literal::Str(_) | Literal::RawStr(_) => return Err(CgErr("matching on string literals is not yet supported by codegen — Phase 16".into())),
                    other => self.literal(other, ty, false)?,
                };
                Ok(self.compare(BinaryOp::EqEq, v, lit, ty)?.into_int_value())
            }
            Pattern::Tuple(subs) => {
                let Ty::Tuple(tys) = ty else { return Err(CgErr(format!("a tuple pattern cannot match `{}`", ty))) };
                if tys.len() != subs.len() {
                    return Err(CgErr("tuple pattern arity mismatch".into()));
                }
                let tys = tys.clone();
                let st = self.llty(ty)?;
                let mut acc = t;
                for (i, (p, ft)) in subs.iter().zip(tys.iter()).enumerate() {
                    let fp = self.builder.build_struct_gep(st, place, i as u32, "tp")?;
                    let c = self.pat_test(p, fp, ft, binds, test)?;
                    if test {
                        acc = self.builder.build_and(acc, c, "")?;
                    }
                }
                Ok(acc)
            }
            Pattern::TupleStruct(name, subs) => {
                if let Some(variants) = self.variants_of(ty) {
                    let Some(idx) = self.variant_index(name, ty) else {
                        return Err(CgErr(format!("`{}` is not a variant of `{}`", name, ty)));
                    };
                    let ftys = variants[idx].1.clone();
                    if ftys.len() != subs.len() {
                        return Err(CgErr(format!("`{}` has {} field(s), the pattern has {}", name, ftys.len(), subs.len())));
                    }
                    let mut acc = if test { self.tag_is(ty, place, idx)? } else { t };
                    for (i, (p, ft)) in subs.iter().zip(ftys.iter()).enumerate() {
                        self.forbid_move_out_of_drop_type(ty, p, ft)?;
                        let fp = self.payload_ptr(ty, place, idx, i)?;
                        let c = self.pat_test(p, fp, ft, binds, test)?;
                        if test {
                            acc = self.builder.build_and(acc, c, "")?;
                        }
                    }
                    return Ok(acc);
                }
                if let Ty::Named(n) = ty {
                    if let Some((fields, true)) = self.structs.get(n).cloned() {
                        if n == name && fields.len() == subs.len() {
                            let st = self.llty(ty)?;
                            let mut acc = t;
                            for (i, (p, (_, ft))) in subs.iter().zip(fields.iter()).enumerate() {
                                self.forbid_move_out_of_drop_type(ty, p, ft)?;
                                let fp = self.builder.build_struct_gep(st, place, i as u32, "sp")?;
                                let c = self.pat_test(p, fp, ft, binds, test)?;
                                if test {
                                    acc = self.builder.build_and(acc, c, "")?;
                                }
                            }
                            return Ok(acc);
                        }
                    }
                }
                Err(CgErr(format!("pattern `{}(..)` does not match type `{}`", name, ty)))
            }
            Pattern::Or(alts) => {
                let mut acc = self.int_ty(1).const_zero();
                for a in alts {
                    let before = binds.len();
                    let c = self.pat_test(a, place, ty, binds, test)?;
                    if binds.len() != before {
                        return unsupported("variable bindings inside an or-pattern", 16);
                    }
                    if test {
                        acc = self.builder.build_or(acc, c, "")?;
                    }
                }
                Ok(if test { acc } else { t })
            }
            // FLAGGED: Document 25 §2.5 does not schedule array patterns; proposed with Phase 16 (slices / `Iterable`).
            Pattern::Array(..) => unsupported("array patterns (not scheduled in Document 25 §2.5; proposed with the slice work)", 16),
        }
    }

    /// Document 6 §9.9 rule 5: a pattern that moves an owning field out of an owned value of a type
    /// that implements `Drop` is an error (matching through a reference, or binding Copy fields, is fine).
    fn forbid_move_out_of_drop_type(&mut self, ty: &Ty, sub: &Pattern, ft: &Ty) -> R<()> {
        let Ty::Named(n) = ty else { return Ok(()) };
        if self.cur_match_by_ref || self.drop_impl_key(n).is_none() || !self.needs_drop(ft) {
            return Ok(());
        }
        let binds = match sub {
            Pattern::Ident(b) => !b.contains("::") && self.variant_index(b, ft).is_none(),
            Pattern::Mut(_) => true,
            Pattern::Wildcard | Pattern::Literal(_) => false,
            _ => true,
        };
        if binds {
            return Err(CgErr(format!("cannot move a field of type `{}` out of `{}` with a pattern: a type that implements `Drop` cannot be taken apart (Document 6 §9.9, rule 5); match on a reference instead", ft, n)));
        }
        Ok(())
    }

    fn tag_is(&mut self, ty: &Ty, place: PointerValue<'ctx>, idx: usize) -> R<IntValue<'ctx>> {
        let tag = self.enum_tag(ty, place)?;
        Ok(self.builder.build_int_compare(IntPredicate::EQ, tag, self.int_ty(32).const_int(idx as u64, false), "is")?)
    }

    fn arm_body(&mut self, body: &MatchArmBody, slot: Option<PointerValue<'ctx>>, merge: BasicBlock<'ctx>) -> R<()> {
        let (v, ty) = match body {
            MatchArmBody::Expr(e) => {
                let ty = self.ty_of(e)?;
                (self.expr(e)?, if self.dead { Ty::Never } else { ty })
            }
            MatchArmBody::Block(b) => self.gen_block(b)?,
        };
        if let (Some(s), true) = (slot, ty != Ty::Never) {
            self.builder.build_store(s, v)?;
        }
        // drop the arm's bindings before leaving the arm
        self.emit_top_frame_if_live()?;
        self.builder.build_unconditional_branch(merge)?;
        Ok(())
    }

    fn gen_match(&mut self, m: &MatchExpr, ty: &Ty) -> R<V<'ctx>> {
        let by_ref = self.by_ref_matches.contains(&(m as *const MatchExpr as usize));
        let saved_by_ref = std::mem::replace(&mut self.cur_match_by_ref, by_ref);
        let r = self.gen_match_inner(m, ty);
        self.cur_match_by_ref = saved_by_ref;
        r
    }

    fn gen_match_inner(&mut self, m: &MatchExpr, ty: &Ty) -> R<V<'ctx>> {
        let by_ref = self.cur_match_by_ref;
        let mut sty = self.ty_of(&m.scrutinee)?;
        // a place scrutinee is matched in place (bindings move their parts out of it); an rvalue
        // lives in a temporary that is dropped with the statement
        let place = match &sty {
            Ty::Ref(_, inner) if by_ref && !matches!(**inner, Ty::Array(_) | Ty::Str) => {
                // matching through a reference: the pointer value is the place of the referent
                let pv = self.expr(&m.scrutinee)?.into_pointer_value();
                sty = (**inner).clone();
                pv
            }
            _ => self.place_or_spill(&m.scrutinee)?.0,
        };
        let slot = if is_unit_like(ty) { None } else { Some(self.alloca_ty(ty, "match")?) };
        let merge = self.new_block("match_end");
        if self.switchable(&m.arms, &sty) {
            self.match_switch(m, &sty, place, slot, merge)?;
        } else {
            self.match_chain(m, &sty, place, slot, merge)?;
        }
        self.position(merge);
        match slot {
            Some(s) => self.load(s, ty),
            None => Ok(self.unit()),
        }
    }

    /// Dense / enum-tag matches: one LLVM `switch` (Document 17 §6).
    fn match_switch(&mut self, m: &MatchExpr, sty: &Ty, place: PointerValue<'ctx>, slot: Option<PointerValue<'ctx>>, merge: BasicBlock<'ctx>) -> R<()> {
        let discr: IntValue = if self.variants_of(sty).is_some() {
            self.enum_tag(sty, place)?
        } else {
            self.load(place, sty)?.into_int_value()
        };
        let origin = self.builder.get_insert_block().unwrap();
        let dty = discr.get_type();
        let arm_bbs: Vec<BasicBlock> = m.arms.iter().map(|_| self.new_block("arm")).collect();
        let mut cases: Vec<(IntValue<'ctx>, BasicBlock<'ctx>)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut default: Option<BasicBlock<'ctx>> = None;
        for (arm, bb) in m.arms.iter().zip(arm_bbs.iter()) {
            for p in flatten_patterns(&arm.patterns) {
                match self.sw_kind(p, sty) {
                    Some(SwKind::Const(c)) => {
                        if seen.insert(c) {
                            cases.push((dty.const_int(c, false), *bb));
                        }
                    }
                    Some(SwKind::CatchAll) => {
                        if default.is_none() {
                            default = Some(*bb);
                        }
                    }
                    None => return Err(CgErr("internal: unswitchable pattern in a switch".into())),
                }
            }
        }
        let default_bb = match default {
            Some(d) => d,
            None => {
                let u = self.new_block("match_unreachable");
                self.builder.position_at_end(u);
                self.builder.build_unreachable()?;
                u
            }
        };
        self.builder.position_at_end(origin);
        self.builder.build_switch(discr, default_bb, &cases)?;
        for (arm, bb) in m.arms.iter().zip(arm_bbs.iter()) {
            self.position(*bb);
            self.push_scope();
            let flat = flatten_patterns(&arm.patterns);
            let r = (|| -> R<()> {
                if let Some(p) = flat.first() {
                    let mut binds = Vec::new();
                    self.pat_test(p, place, sty, &mut binds, false)?;
                    let pending = self.materialize(binds)?;
                    self.commit_binds(pending)?;
                }
                self.arm_body(&arm.body, slot, merge)
            })();
            self.pop_scope(false)?;
            r?;
        }
        Ok(())
    }

    /// General matches (guards, tuples, structs, floats, ...): a chain of tests.
    fn match_chain(&mut self, m: &MatchExpr, sty: &Ty, place: PointerValue<'ctx>, slot: Option<PointerValue<'ctx>>, merge: BasicBlock<'ctx>) -> R<()> {
        for arm in &m.arms {
            let flat = flatten_patterns(&arm.patterns);
            let mut binds = Vec::new();
            let mut cond = self.int_ty(1).const_zero();
            for p in &flat {
                let before = binds.len();
                let c = self.pat_test(p, place, sty, &mut binds, true)?;
                if flat.len() > 1 && binds.len() != before {
                    return unsupported("variable bindings in an or-pattern arm", 16);
                }
                cond = self.builder.build_or(cond, c, "")?;
            }
            let body_bb = self.new_block("arm");
            let next_bb = self.new_block("arm_next");
            self.builder.build_conditional_branch(cond, body_bb, next_bb)?;
            self.position(body_bb);
            self.push_scope();
            let res = (|| -> R<()> {
                let pending = self.materialize(binds)?;
                if let Some(g) = &arm.guard {
                    // the guard sees copies; the bindings take ownership only once it passed
                    self.push_frame(false);
                    let gv = self.expr_as(g, &Ty::Bool)?.into_int_value();
                    self.pop_frame(true)?;
                    let go = self.new_block("guard_ok");
                    self.builder.build_conditional_branch(gv, go, next_bb)?;
                    self.position(go);
                }
                self.commit_binds(pending)?;
                self.arm_body(&arm.body, slot, merge)
            })();
            self.pop_scope(false)?;
            res?;
            self.position(next_bb);
        }
        // Exhaustiveness (checked earlier) makes this unreachable.
        self.builder.build_unreachable()?;
        Ok(())
    }

    // ---- `?` --------------------------------------------------------------------

    fn propagate(&mut self, inner: &Expr) -> R<V<'ctx>> {
        let oty = self.ty_of(inner)?;
        let v = self.expr(inner)?;
        let place = self.spill(v, &oty)?;
        let ret = self.ret_ty.clone();
        let (ok_ty, is_result) = match &oty {
            Ty::ResultTy(ok, _) => ((**ok).clone(), true),
            Ty::OptionTy(some) => ((**some).clone(), false),
            other => return Err(CgErr(format!("`?` needs a `Result` or `Option`, found `{}`", other))),
        };
        let tag = self.enum_tag(&oty, place)?;
        let ok_idx = 0u64; // Ok / Some are both variant 0
        let is_ok = self.builder.build_int_compare(IntPredicate::EQ, tag, self.int_ty(32).const_int(ok_idx, false), "is_ok")?;
        let ok_bb = self.new_block("q_ok");
        let err_bb = self.new_block("q_err");
        self.builder.build_conditional_branch(is_ok, ok_bb, err_bb)?;
        self.position(err_bb);
        if is_result {
            let Ty::ResultTy(_, src_err) = &oty else { unreachable!() };
            let Ty::ResultTy(_, tgt_err) = &ret else {
                return Err(CgErr(format!("`?` on a `Result` needs the function to return `Result<_, E>`, it returns `{}`", ret)));
            };
            // Document 11 §2: a different error type is converted through a real `impl From<Src> for Target`.
            let converter = if src_err != tgt_err {
                match self.trait_impls.get(&(tgt_err.to_string(), crate::types::trait_label("From", std::slice::from_ref(src_err)), "from".to_string())).cloned() {
                    Some(k) => Some(k),
                    None => {
                        return Err(CgErr(format!(
                            "`?` cannot convert the error type `{}` into `{}`: there is no `impl From<{}> for {}`",
                            src_err, tgt_err, src_err, tgt_err
                        )))
                    }
                }
            } else {
                None
            };
            let ep = self.payload_ptr(&oty, place, 1, 0)?;
            let mut ev = self.load(ep, src_err)?;
            if let Some(k) = converter {
                let fv = self.fns[&k].val;
                let tgt_lt = self.llty(tgt_err)?;
                let (a, sret) = self.abi_args(&[ev.into()], Some(tgt_lt))?;
                let call = self.builder.build_call(fv, &a, "from")?;
                let Some(v) = self.abi_result(call, sret, Some(tgt_lt))? else { return Err(CgErr("internal: `from` returned no value".into())) };
                ev = v;
            }
            let out = self.make_enum(&ret, 1, vec![ev])?;
            self.return_value(out)?;
        } else {
            if !matches!(ret, Ty::OptionTy(_)) {
                return Err(CgErr(format!("`?` on an `Option` needs the function to return `Option<_>`, it returns `{}`", ret)));
            }
            let out = self.make_enum(&ret, 1, Vec::new())?;
            self.return_value(out)?;
        }
        self.position(ok_bb);
        if is_unit_like(&ok_ty) {
            return Ok(self.unit());
        }
        let fp = self.payload_ptr(&oty, place, 0, 0)?;
        self.load(fp, &ok_ty)
    }

    // ---- calls --------------------------------------------------------------------

    fn call(&mut self, whole: &Expr, callee: &Expr, args: &[Arg]) -> R<V<'ctx>> {
        if let Expr::TurbofishPath { path, .. } = callee {
            if path.len() == 1 && (path[0] == "channel" || path[0] == "channelUnbounded") && !self.fns.contains_key(path[0].as_str()) {
                return self.chan_new(whole, path[0] == "channelUnbounded", args);
            }
        }
        if let Expr::TurbofishPath { path, gens } = callee {
            if path.len() == 1 && (path[0] == "sizeOf" || path[0] == "alignOf") && !self.fns.contains_key(path[0].as_str()) {
                return self.gen_size_of(&path[0], &gens[0].1[0]);
            }
        }
        match callee {
            Expr::Ident(name) => {
                if matches!(self.lookup_local(name), Some((_, Ty::Fn(..)))) {
                    return self.call_value(callee, args);
                }
                let user_fn = self.fns.contains_key(name.as_str());
                if !user_fn {
                    match name.as_str() {
                        "Ok" | "Err" | "Some" => return self.ctor_call(whole, name, args),
                        "panic" => return self.gen_panic(args),
                        "alloc" | "dealloc" => return self.gen_alloc_call(name, args),
                        "copyNonOverlapping" | "copy" | "dropInPlace" => return self.gen_ptr_intrinsic(name, args),
                        "drop" => return self.gen_drop_call(args),
                        "pinToCore" => return self.gen_pin_to_core(&args[0].value),
                        "__actor_new" => return self.gen_actor_new(args),
                        "__await_yield" if self.async_item.is_some() => return self.gen_await_yield(),
                        "__await_sleep" if self.async_item.is_some() => return self.gen_await_sleep(&args[0].value),
                        "__await_host" if self.async_item.is_some() => return self.gen_await_host(&args[0].value),
                        "assert" => return self.gen_assert(args),
                        "ensure" => return self.gen_ensure(whole, args),
                        "print" | "println" | "eprint" | "eprintln" => return self.gen_print(name, args),
                        _ => {}
                    }
                }
                if user_fn {
                    let key = name.clone();
                    return self.call_fn(&key, name, None, args, whole as *const Expr as usize);
                }
                if args.iter().any(|a| a.name.is_some()) {
                    return Err(CgErr(format!("named arguments are only allowed when calling a function, not `{}` (Document 10 §2)", name)));
                }
                if let Some((fields, true)) = self.structs.get(name.as_str()).cloned() {
                    if fields.len() != args.len() {
                        return Err(CgErr(format!("`{}` has {} field(s), found {} argument(s)", name, fields.len(), args.len())));
                    }
                    let mut vals = Vec::new();
                    for (a, (_, t)) in args.iter().zip(fields.iter()) {
                        vals.push(self.expr_as(&a.value, t)?);
                    }
                    return self.build_struct(&Ty::Named(name.clone()), vals);
                }
                if self.lookup_local(name).is_some() {
                    return self.call_value(callee, args);
                }
                Err(CgErr(format!("unknown function `{}` (standard-library functions arrive with the prelude in Phase 16)", name)))
            }
            Expr::Path(path) => {
                if path.len() == 2 && path[0] == "thread" && path[1] == "spawnOS" && args.len() == 1 {
                    return self.gen_spawn(&args[0].value, true);
                }
                if let [tn, fname] = path.as_slice() {
                    let ty = self.ty_of(whole)?;
                    // enum variant constructor `Enum::Variant(..)`
                    let enum_ty = if tn == "Self" { self.cur_self.clone().unwrap_or_else(|| ty.clone()) } else { ty.clone() };
                    if let Some(idx) = self.variant_index(fname, &enum_ty) {
                        if matches!(&enum_ty, Ty::Named(n) if n == tn || tn == "Self") {
                            let ftys = self.variants_of(&enum_ty).unwrap()[idx].1.clone();
                            if ftys.len() != args.len() {
                                return Err(CgErr(format!("`{}` takes {} field(s), found {}", path.join("::"), ftys.len(), args.len())));
                            }
                            let mut vals = Vec::new();
                            for (a, t) in args.iter().zip(ftys.iter()) {
                                vals.push(self.expr_as(&a.value, t)?);
                            }
                            return self.make_enum(&enum_ty, idx, vals);
                        }
                    }
                    // associated function `Type::name(..)` / `Self::name(..)`
                    let tystr = if tn == "Self" {
                        self.cur_self.as_ref().map(|t| t.to_string()).ok_or_else(|| CgErr("`Self` used outside an `impl` block".into()))?
                    } else {
                        resolve_type(&Type::Primitive(tn.clone())).to_string()
                    };
                    let mut chosen = self.find_method(&tystr, fname);
                    // several impls of one generic trait (`From<A>`, `From<B>`): the type
                    // checker recorded which one this call means
                    if let Some(label) = self.choices.get(&(whole as *const Expr as usize)) {
                        if let Some(k) = self.trait_impls.get(&(tystr.clone(), label.clone(), fname.clone())) {
                            chosen = Some(k.clone());
                        }
                    }
                    if let Some(key) = chosen {
                        if self.fns[&key].self_kind.is_some() {
                            return Err(CgErr(format!("`{}::{}` takes `self`: call it as `value.{}(..)`", tystr, fname, fname)));
                        }
                        let display = format!("{}::{}", tystr, fname);
                        return self.call_fn(&key, &display, None, args, whole as *const Expr as usize);
                    }
                    if tn == "Box" && fname == "new" {
                        let Ty::Generic(_, ga) = &ty else { return Err(CgErr("internal: `Box::new` is not typed as a Box".into())) };
                        let Some(crate::types::GenericArg::Type(inner)) = ga.first() else { return Err(CgErr("internal: `Box` without a type argument".into())) };
                        let inner = inner.clone();
                        let v = self.expr_as(&args[0].value, &inner)?;
                        return self.box_new(&inner, v);
                    }
                    if tn == "Box" && fname == "newIn" {
                        let Ty::Generic(_, ga) = &ty else { return Err(CgErr("internal: `Box::newIn` is not typed as a Box".into())) };
                        let (Some(crate::types::GenericArg::Type(inner)), Some(crate::types::GenericArg::Type(a))) = (ga.first(), ga.get(1)) else {
                            return Err(CgErr("internal: `Box::newIn` without its type arguments".into()));
                        };
                        let (inner, a) = (inner.clone(), a.clone());
                        let v = self.expr_as(&args[0].value, &inner)?;
                        let alloc = self.expr(&args[1].value)?.into_pointer_value();
                        let ut = self.usize_ty();
                        let lt = self.llty(&inner)?;
                        let size = self.td.get_abi_size(&lt).max(1);
                        let align = (self.td.get_abi_alignment(&lt) as u64).max(1);
                        let p = self.call_allocator_alloc(&a, alloc, ut.const_int(size, false), ut.const_int(align, false))?;
                        self.builder.build_store(p, v)?;
                        let ptrt = self.context.ptr_type(AddressSpace::default());
                        let st = self.context.struct_type(&[ptrt.into(), ptrt.into()], false);
                        let mut agg = st.get_undef();
                        agg = self.builder.build_insert_value(agg, p, 0, "data")?.into_struct_value();
                        agg = self.builder.build_insert_value(agg, alloc, 1, "alloc")?.into_struct_value();
                        return Ok(agg.into());
                    }
                    if tn == "String" && fname == "from" {
                        let at = self.ty_of(&args[0].value)?;
                        if at == Ty::StringTy {
                            return self.expr(&args[0].value);
                        }
                        let v = self.expr_as(&args[0].value, &at)?;
                        return self.string_from_str(v);
                    }
                    if fname == "new" && !self.structs.contains_key(tn.as_str()) && (crate::locks::is_lock_generic(tn) || tn == "Spinlock") {
                        return self.lock_new(&ty, args);
                    }
                    if tn == "Atomic" && fname == "new" {
                        let Ty::Generic(_, ga) = &ty else { return Err(CgErr("internal: `Atomic::new` is not typed as an Atomic".into())) };
                        let Some(crate::types::GenericArg::Type(inner)) = ga.first() else { return Err(CgErr("internal: `Atomic` without a type argument".into())) };
                        let inner = inner.clone();
                        let v = self.expr_as(&args[0].value, &inner)?;
                        return self.atomic_to_storage(&inner, v);
                    }
                    if matches!(tn.as_str(), "Rc" | "Arc") && fname == "new" {
                        let Ty::Generic(_, ga) = &ty else { return Err(CgErr("internal: `new` is not typed as an Rc/Arc".into())) };
                        let Some(crate::types::GenericArg::Type(inner)) = ga.first() else { return Err(CgErr("internal: `Rc` without a type argument".into())) };
                        let inner = inner.clone();
                        let v = self.expr_as(&args[0].value, &inner)?;
                        return self.rc_new(&inner, v);
                    }
                    if matches!(tn.as_str(), "Rc" | "Arc") && matches!(fname.as_str(), "strongCount" | "weakCount") {
                        return self.rc_count(&args[0].value, fname);
                    }
                    if matches!(tn.as_str(), "Rc" | "Arc" | "Weak") {
                        return Err(CgErr(format!("no associated function `{}::{}` exists (the pointer types have `new`, `clone`, `downgrade`, `upgrade`, `strongCount`, `weakCount`)", tn, fname)));
                    }
                    return Err(CgErr(format!("no associated function `{}::{}` found", tn, fname)));
                }
                unsupported("calling a path (modules)", 14)
            }
            _ => self.call_value(callee, args),
        }
    }

    fn ctor_call(&mut self, whole: &Expr, name: &str, args: &[Arg]) -> R<V<'ctx>> {
        let ty = self.ty_of(whole)?;
        let Some(idx) = self.variant_index(name, &ty) else {
            return Err(CgErr(format!("cannot determine the full type of `{}(..)`: add a type annotation", name)));
        };
        if args.len() != 1 {
            return Err(CgErr(format!("`{}` takes exactly one argument", name)));
        }
        let pty = self.variants_of(&ty).unwrap()[idx].1[0].clone();
        let v = self.expr_as(&args[0].value, &pty)?;
        self.make_enum(&ty, idx, vec![v])
    }

    /// `drop(x)`: moves `x` into a temporary and runs its drop glue right away.
    fn gen_drop_call(&mut self, args: &[Arg]) -> R<V<'ctx>> {
        let ty = self.ty_of(&args[0].value)?;
        let v = self.expr_as(&args[0].value, &ty)?;
        if self.needs_drop(&ty) && ty != Ty::Never {
            let tmp = self.alloca_owning(&ty, "dropped")?;
            self.builder.build_store(tmp, v)?;
            self.drop_in_place(tmp, &ty)?;
        }
        Ok(self.unit())
    }

    /// Drops the top frame's entries when the current block is still live.
    pub(super) fn emit_top_frame_if_live(&mut self) -> R<()> {
        if self.dead {
            return Ok(());
        }
        self.emit_top_frame()
    }

    /// The pointer value of a receiver/argument of type `*T` (through any references).
    fn ptr_operand(&mut self, e: &Expr, ty: &Ty) -> R<PointerValue<'ctx>> {
        let mut v = self.expr(e)?;
        let mut t = ty.clone();
        while let Ty::Ref(_, i) = t {
            let ptrt = self.context.ptr_type(AddressSpace::default());
            v = self.builder.build_load(ptrt, v.into_pointer_value(), "deref")?;
            t = *i;
        }
        Ok(v.into_pointer_value())
    }

    /// Pointer methods (Document 23 §17.13): `add sub offset offsetFrom isNull read write`.
    /// A value of the element type as the storage integer/pointer of an `Atomic<T>` (`bool` -> `i8`).
    fn atomic_to_storage(&mut self, et: &Ty, v: V<'ctx>) -> R<V<'ctx>> {
        if *et == Ty::Bool {
            let i8t = self.context.i8_type();
            return Ok(self.builder.build_int_z_extend(v.into_int_value(), i8t, "abool")?.into());
        }
        Ok(v)
    }

    /// The storage integer of an `Atomic<T>` back to a value of the element type.
    fn atomic_from_storage(&mut self, et: &Ty, v: V<'ctx>) -> R<V<'ctx>> {
        if *et == Ty::Bool {
            let z = self.context.i8_type().const_zero();
            return Ok(self.builder.build_int_compare(IntPredicate::NE, v.into_int_value(), z, "bval")?.into());
        }
        Ok(v)
    }

    fn llvm_ordering(o: crate::atomics::Ord5) -> inkwell::AtomicOrdering {
        use crate::atomics::Ord5;
        match o {
            Ord5::Relaxed => inkwell::AtomicOrdering::Monotonic,
            Ord5::Acquire => inkwell::AtomicOrdering::Acquire,
            Ord5::Release => inkwell::AtomicOrdering::Release,
            Ord5::AcqRel => inkwell::AtomicOrdering::AcquireRelease,
            Ord5::SeqCst => inkwell::AtomicOrdering::SequentiallyConsistent,
        }
    }

    /// Methods of `Atomic<T>` (Document 14 §9.4): straight LLVM `load atomic` / `store atomic` /
    /// `atomicrmw` / `cmpxchg` with exactly the requested ordering; no lock, no runtime call.
    fn atomic_method(&mut self, receiver: &Expr, rty: &Ty, et: &Ty, name: &str, args: &[Arg]) -> R<V<'ctx>> {
        use crate::atomics::{parse_ordering, Ord5};
        // the address of the atomic: through references, `Box`, `Rc`, `Arc`
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let mut boxed = false;
        let mut t = rty.clone();
        loop {
            match t {
                Ty::Ref(_, i) => t = *i,
                Ty::Generic(ref n, ref a) if (matches!(n.as_str(), "Box" | "Rc" | "Arc") || crate::locks::is_guard_generic(n)) && !a.is_empty() => {
                    boxed = true;
                    match &a[0] {
                        crate::types::GenericArg::Type(x) => t = x.clone(),
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        let addr: PointerValue<'ctx> = if boxed {
            let (p, t0) = self.place_or_spill(receiver)?;
            let (mut p, mut t0) = (p, t0);
            while let Ty::Ref(_, i) = &t0 {
                p = self.builder.build_load(ptrt, p, "deref")?.into_pointer_value();
                t0 = (**i).clone();
            }
            self.peel_box_place(p, t0)?.0
        } else if matches!(rty, Ty::Ref(..)) {
            let mut v = self.expr(receiver)?;
            let mut cur = rty.clone();
            while let Ty::Ref(_, i) = &cur {
                if matches!(**i, Ty::Ref(..)) {
                    v = self.builder.build_load(ptrt, v.into_pointer_value(), "deref")?;
                    cur = (**i).clone();
                } else {
                    break;
                }
            }
            v.into_pointer_value()
        } else {
            self.place_or_spill(receiver)?.0
        };
        let is_ptr = matches!(et, Ty::RawPtr(..));
        let ut = self.usize_ty();
        // the integer type the instruction works on: the element, a byte for `bool`, an address for a pointer
        let it = if is_ptr {
            ut
        } else if *et == Ty::Bool {
            self.context.i8_type()
        } else {
            self.llty(et)?.into_int_type()
        };
        let nvals = match name {
            "load" => 0,
            "compareAndSwap" => 2,
            _ => 1,
        };
        let ord = if args.len() > nvals { parse_ordering(&args[nvals].value).map_err(CgErr)? } else { Ord5::SeqCst };
        let lo = Self::llvm_ordering(ord);
        let align = (self.td.get_abi_size(&it)) as u32;
        // a value argument in the storage representation (pointer -> address, bool -> byte)
        let operand = |this: &mut Self, e: &Expr| -> R<IntValue<'ctx>> {
            let v = this.expr_as(e, et)?;
            if is_ptr {
                Ok(this.builder.build_ptr_to_int(v.into_pointer_value(), ut, "p2i")?)
            } else {
                Ok(this.atomic_to_storage(et, v)?.into_int_value())
            }
        };
        let finish = |this: &mut Self, v: IntValue<'ctx>| -> R<V<'ctx>> {
            if is_ptr {
                Ok(this.builder.build_int_to_ptr(v, ptrt, "i2p")?.into())
            } else {
                this.atomic_from_storage(et, v.into())
            }
        };
        match name {
            "load" => {
                let l = self.builder.build_load(it, addr, "aload")?;
                let inst = l.as_instruction_value().ok_or_else(|| CgErr("internal: atomic load".into()))?;
                inst.set_alignment(align).map_err(|e| CgErr(format!("internal: {:?}", e)))?;
                inst.set_atomic_ordering(lo).map_err(|e| CgErr(format!("internal: {:?}", e)))?;
                finish(self, l.into_int_value())
            }
            "store" => {
                let v = operand(self, &args[0].value)?;
                let st = self.builder.build_store(addr, v)?;
                st.set_alignment(align).map_err(|e| CgErr(format!("internal: {:?}", e)))?;
                st.set_atomic_ordering(lo).map_err(|e| CgErr(format!("internal: {:?}", e)))?;
                Ok(self.unit())
            }
            "swap" | "fetchAdd" | "fetchSub" | "fetchAnd" | "fetchOr" | "fetchXor" => {
                let v = operand(self, &args[0].value)?;
                let op = match name {
                    "swap" => inkwell::AtomicRMWBinOp::Xchg,
                    "fetchAdd" => inkwell::AtomicRMWBinOp::Add,
                    "fetchSub" => inkwell::AtomicRMWBinOp::Sub,
                    "fetchAnd" => inkwell::AtomicRMWBinOp::And,
                    "fetchOr" => inkwell::AtomicRMWBinOp::Or,
                    _ => inkwell::AtomicRMWBinOp::Xor,
                };
                let old = self.builder.build_atomicrmw(op, addr, v, lo)?;
                finish(self, old)
            }
            "compareAndSwap" => {
                let exp = operand(self, &args[0].value)?;
                let new = operand(self, &args[1].value)?;
                let fo = Self::llvm_ordering(ord.cas_failure());
                let r = self.builder.build_cmpxchg(addr, exp, new, lo, fo)?;
                let old = self.builder.build_extract_value(r, 0, "cas_old")?.into_int_value();
                let ok = self.builder.build_extract_value(r, 1, "cas_ok")?.into_int_value();
                let oldv = finish(self, old)?;
                // `Result<T, T>`: `Ok(previous)` on success, `Err(actual)` on failure
                let whole = Ty::ResultTy(Box::new(et.clone()), Box::new(et.clone()));
                let okv = self.make_enum(&whole, 0, vec![oldv])?;
                let errv = self.make_enum(&whole, 1, vec![oldv])?;
                Ok(self.builder.build_select(ok, okv, errv, "cas_res")?)
            }
            other => Err(CgErr(format!("internal: atomic method `{}`", other))),
        }
    }

    fn ptr_method(&mut self, receiver: &Expr, rty: &Ty, name: &str, args: &[Arg]) -> R<V<'ctx>> {
        let Ty::RawPtr(_, pointee) = strip_ref_ty(rty).clone() else { unreachable!() };
        let pointee = *pointee;
        let p = self.ptr_operand(receiver, rty)?;
        let elt = self.llty(&pointee)?;
        let i64t = self.int_ty(64);
        match name {
            "isNull" => Ok(self.builder.build_is_null(p, "isnull")?.into()),
            "add" | "sub" | "offset" => {
                let want = if name == "offset" { Ty::Isize } else { Ty::Usize };
                let n = self.expr_as(&args[0].value, &want)?.into_int_value();
                let n = if n.get_type().get_bit_width() < 64 { self.builder.build_int_s_extend(n, i64t, "n")? } else { n };
                let idx = if name == "sub" { self.builder.build_int_neg(n, "neg")? } else { n };
                // a plain (non-`inbounds`) GEP: the address arithmetic wraps and never traps
                let r = unsafe { self.builder.build_gep(elt, p, &[idx], "padd")? };
                Ok(r.into())
            }
            "offsetFrom" => {
                let q = self.ptr_operand(&args[0].value, &self.ty_of(&args[0].value)?)?;
                if self.td.get_abi_size(&elt) == 0 {
                    return Ok(i64t.const_zero().into());
                }
                Ok(self.builder.build_ptr_diff(elt, p, q, "pdiff")?.into())
            }
            "read" => self.load(p, &pointee),
            "write" => {
                let v = self.expr_as(&args[0].value, &pointee)?;
                self.builder.build_store(p, v)?;
                Ok(self.unit())
            }
            other => Err(CgErr(format!("internal: pointer method `{}`", other))),
        }
    }

    /// `copyNonOverlapping(src, dst, count)`, `copy(src, dst, count)`, `dropInPlace(p)`.
    fn gen_ptr_intrinsic(&mut self, name: &str, args: &[Arg]) -> R<V<'ctx>> {
        let st = self.ty_of(&args[0].value)?;
        let Ty::RawPtr(_, pointee) = strip_ref_ty(&st).clone() else { return Err(CgErr(format!("`{}` takes a pointer", name))) };
        let pointee = *pointee;
        if name == "dropInPlace" {
            let p = self.ptr_operand(&args[0].value, &st)?;
            if self.needs_drop(&pointee) {
                let g = self.drop_glue(&pointee)?;
                self.builder.build_call(g, &[p.into()], "")?;
            }
            return Ok(self.unit());
        }
        let src = self.ptr_operand(&args[0].value, &st)?;
        let dt = self.ty_of(&args[1].value)?;
        let dst = self.ptr_operand(&args[1].value, &dt)?;
        let count = self.expr_as(&args[2].value, &Ty::Usize)?.into_int_value();
        let elt = self.llty(&pointee)?;
        let size = self.td.get_abi_size(&elt);
        let align = self.td.get_abi_alignment(&elt).max(1);
        let bytes = self.builder.build_int_mul(count, count.get_type().const_int(size, false), "bytes")?;
        if name == "copyNonOverlapping" {
            self.builder.build_memcpy(dst, align, src, align, bytes)?;
        } else {
            self.builder.build_memmove(dst, align, src, align, bytes)?;
        }
        Ok(self.unit())
    }

    /// `sizeOf::<T>()` / `alignOf::<T>()`.
    fn gen_size_of(&mut self, name: &str, t: &Type) -> R<V<'ctx>> {
        let ty = self.rty(t);
        let lt = self.llty(&ty)?;
        let n = if name == "sizeOf" { self.td.get_abi_size(&lt) } else { self.td.get_abi_alignment(&lt) as u64 };
        Ok(self.usize_ty().const_int(n, false).into())
    }

    /// `alloc(size, align)` / `dealloc(ptr, size, align)` lower to the single internal allocation interface.
    fn gen_alloc_call(&mut self, name: &str, args: &[Arg]) -> R<V<'ctx>> {
        let (fa, fd) = self.alloc_fns();
        let us = Ty::Usize;
        if name == "alloc" {
            let size = self.expr_as(&args[0].value, &us)?;
            let align = self.expr_as(&args[1].value, &us)?;
            let call = self.builder.build_call(fa, &[size.into(), align.into()], "alloc")?;
            let ValueKind::Basic(r) = call.try_as_basic_value() else { return Err(CgErr("internal: alloc result".into())) };
            Ok(r)
        } else {
            let p = self.expr_as(&args[0].value, &Ty::RawPtr(true, Box::new(Ty::U8)))?;
            let size = self.expr_as(&args[1].value, &us)?;
            let align = self.expr_as(&args[2].value, &us)?;
            self.builder.build_call(fd, &[p.into(), size.into(), align.into()], "")?;
            Ok(self.unit())
        }
    }

    fn gen_panic(&mut self, args: &[Arg]) -> R<V<'ctx>> {
        if args.len() != 1 {
            return Err(CgErr("`panic` takes exactly one argument".into()));
        }
        let msg = self.expr_as(&args[0].value, &Ty::Ref(false, Box::new(Ty::Str)))?.into_struct_value();
        let p = self.builder.build_extract_value(msg, 0, "p")?;
        let n = self.builder.build_extract_value(msg, 1, "n")?;
        let f = self.panic_fn();
        self.builder.build_call(f, &[p.into(), n.into()], "")?;
        self.builder.build_unreachable()?;
        self.terminate();
        Ok(self.unit())
    }

    fn gen_assert(&mut self, args: &[Arg]) -> R<V<'ctx>> {
        if args.len() != 1 {
            return Err(CgErr("`assert` takes exactly one argument".into()));
        }
        // Document 11 §5: `assert` exists in debug builds only.
        if self.opts.release {
            return Ok(self.unit());
        }
        let c = self.expr_as(&args[0].value, &Ty::Bool)?.into_int_value();
        let failed = self.builder.build_not(c, "failed")?;
        self.panic_if(failed, "assertion failed")?;
        Ok(self.unit())
    }

    /// `ensure(cond, err)` (Document 11 §5): always present; `Err(err)` when
    /// `cond` is false, `Ok(())` otherwise.
    fn gen_ensure(&mut self, whole: &Expr, args: &[Arg]) -> R<V<'ctx>> {
        if args.len() != 2 {
            return Err(CgErr("`ensure` takes exactly two arguments".into()));
        }
        let ty = self.ty_of(whole)?;
        let Ty::ResultTy(_, ety) = &ty else { return Err(CgErr(format!("internal: `ensure` typed `{}`", ty))) };
        let ety = (**ety).clone();
        let slot = self.alloca_ty(&ty, "ensure")?;
        let c = self.expr_as(&args[0].value, &Ty::Bool)?.into_int_value();
        let ok_bb = self.new_block("ens_ok");
        let err_bb = self.new_block("ens_err");
        let end_bb = self.new_block("ens_end");
        self.builder.build_conditional_branch(c, ok_bb, err_bb)?;
        self.position(ok_bb);
        let ok_v = self.make_enum(&ty, 0, vec![self.unit()])?;
        self.builder.build_store(slot, ok_v)?;
        self.builder.build_unconditional_branch(end_bb)?;
        self.position(err_bb);
        let ev = self.expr_as(&args[1].value, &ety)?;
        let err_v = self.make_enum(&ty, 1, vec![ev])?;
        self.builder.build_store(slot, err_v)?;
        self.builder.build_unconditional_branch(end_bb)?;
        self.position(end_bb);
        self.load(slot, &ty)
    }
}

/// Does a value of this type carry a reference (so passing it on may point into a frame)?
fn ty_has_ref(t: &Ty) -> bool {
    match t {
        Ty::Ref(..) => true,
        Ty::Tuple(ts) => ts.iter().any(ty_has_ref),
        Ty::Array(e) | Ty::Fixed(e, _) => ty_has_ref(e),
        _ => false,
    }
}

/// `T` for `T`, `&T`, `&mut T`, `&&T`, ...
pub(super) fn strip_ref_ty(t: &Ty) -> &Ty {
    match t {
        Ty::Ref(_, i) => strip_ref_ty(i),
        other => other,
    }
}
