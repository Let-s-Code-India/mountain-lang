//! `export fn` wrappers of a wasm module (Document 21 §9.3, §9.6, §9.12 items 1–2; Phase 15 milestone M3).
//!
//! Every `export fn name(..) -> ..` of the root package gets a wrapper with the *plain item name* as its wasm export
//! name (`wasm-export-name`) that has only wasm-friendly parameters:
//!  - numbers, `bool`, `char`: `i32` (small integers, `bool`, `char`, `u32`, `usize`, `isize`), `i64`, `f32`, `f64`;
//!  - `String` and the arrays `[T]`, `[T; N]` of numbers: `(ptr, len)`; the wrapper takes **ownership** of the buffer
//!    the glue allocated with `__mtn_alloc(len * size, align)` and turns it into a Mountain `String`/array (no copy,
//!    nothing to free for the glue);
//!  - a result that is a `String` or an array: the wrapper gets a hidden FIRST parameter `out` (the address of three
//!    `usize` words the glue allocated for the call) and stores `(ptr, len, cap)` there; the glue decodes the bytes and
//!    gives the buffer back with `__mtn_dealloc(ptr, cap * size, align)`, exactly as the drop glue would.
//! Everything else is a clear error naming the milestone that adds it.
//!
//! `import "js" fn` (Document 21 §9.5a, §9.12 item 10; milestone M4) is the mirror image: the Mountain function of that
//! name is a generated wrapper that calls the wasm import `<namespace>.<name>` (`wasm-import-module/-name`), with the
//! same wasm types as the exports; a `String`/array argument goes out as `(ptr, len)` (the glue copies it out of memory,
//! the wrapper frees the argument afterwards: Mountain keeps ownership until the call ends), and a `String`/array result
//! is written by the glue into a fresh `__mtn_alloc` buffer whose `(ptr, len, cap)` words land in the hidden FIRST
//! parameter `out`; the wrapper takes ownership of that buffer.

use super::*;

/// One exported function, as the glue generator needs it.
#[derive(Clone, Debug)]
pub struct ExportSig {
    pub name: String,
    pub params: Vec<(String, Ty)>,
    pub ret: Ty,
}

/// One `import "js"` function, as the glue generator needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportSig {
    /// the namespace as written: `"js"` or `"js:console"`
    pub namespace: String,
    pub name: String,
    pub params: Vec<(String, Ty)>,
    pub ret: Ty,
}

/// What the glue needs to know about a module.
#[derive(Clone, Debug, Default)]
pub struct WasmInterface {
    pub exports: Vec<ExportSig>,
    pub imports: Vec<ImportSig>,
    /// `true` when the module has `fn main` (a binary package); a library has no `run()`
    pub has_main: bool,
}

/// How a boundary type of this milestone crosses the boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum BKind {
    Unit,
    Bool,
    Char,
    /// integers up to 32 bits and `usize`/`isize` (wasm32): one `i32`
    Int32 { bits: u32, signed: bool },
    Int64 { signed: bool },
    F32,
    F64,
    Str,
    /// `[T]` (`None`) or `[T; N]` (`Some(N)`) of a numeric `T`
    Arr { elem: Ty, fixed: Option<u64> },
}

/// Classifies `t` as a boundary type of milestone M3 or says why it is not one (yet).
pub fn boundary_kind(t: &Ty) -> Result<BKind, String> {
    Ok(match t {
        Ty::Unit => BKind::Unit,
        Ty::Bool => BKind::Bool,
        Ty::Char => BKind::Char,
        Ty::I8 => BKind::Int32 { bits: 8, signed: true },
        Ty::U8 => BKind::Int32 { bits: 8, signed: false },
        Ty::I16 => BKind::Int32 { bits: 16, signed: true },
        Ty::U16 => BKind::Int32 { bits: 16, signed: false },
        Ty::I32 | Ty::Isize => BKind::Int32 { bits: 32, signed: true },
        Ty::U32 | Ty::Usize => BKind::Int32 { bits: 32, signed: false },
        Ty::I64 => BKind::Int64 { signed: true },
        Ty::U64 => BKind::Int64 { signed: false },
        Ty::F32 => BKind::F32,
        Ty::F64 => BKind::F64,
        Ty::StringTy => BKind::Str,
        Ty::Array(e) if is_numeric(e) => BKind::Arr { elem: (**e).clone(), fixed: None },
        Ty::Fixed(e, n) if is_numeric(e) => BKind::Arr { elem: (**e).clone(), fixed: Some(*n) },
        Ty::I128 | Ty::U128 => return Err("`i128`/`u128` cross the boundary as `bigint` from milestone M5 of Phase 15 on".into()),
        Ty::Array(_) | Ty::Fixed(..) => return Err("arrays of anything but numbers cross the boundary from milestone M5 of Phase 15 on".into()),
        Ty::Tuple(_) | Ty::OptionTy(_) | Ty::ResultTy(..) | Ty::Named(_) | Ty::Generic(..) | Ty::Fn(..) => {
            return Err("tuples, `Option`, `Result`, structs, enums and callbacks cross the boundary from milestone M5 of Phase 15 on".into())
        }
        other => return Err(format!("`{}` is not a boundary type", other)),
    })
}

pub fn is_numeric(t: &Ty) -> bool {
    matches!(t, Ty::I8 | Ty::U8 | Ty::I16 | Ty::U16 | Ty::I32 | Ty::U32 | Ty::I64 | Ty::U64 | Ty::Isize | Ty::Usize | Ty::F32 | Ty::F64)
}

/// size in bytes (= alignment) of a numeric element on wasm32
pub fn elem_size(t: &Ty) -> u64 {
    match t {
        Ty::I8 | Ty::U8 => 1,
        Ty::I16 | Ty::U16 => 2,
        Ty::I32 | Ty::U32 | Ty::Isize | Ty::Usize | Ty::F32 => 4,
        _ => 8,
    }
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    /// The wasm interface of the generated module (valid after `generate`).
    pub fn wasm_interface(&self) -> WasmInterface {
        WasmInterface { exports: self.export_sigs.clone(), imports: self.import_sigs.clone(), has_main: self.fns.contains_key("main") }
    }

    /// Checks every export's types and records its signature (run before any code is generated).
    pub(super) fn collect_exports(&mut self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let list = self.export_fns.clone();
        for (key, name) in &list {
            let Some(info) = self.fns.get(key) else { continue };
            let params: Vec<(String, Ty)> = info.params.iter().map(|p| (p.name.clone(), p.ty.clone())).collect();
            let ret = info.ret.clone();
            if matches!(name.as_str(), "memory" | "run" | "liveBytes" | "instantiate" | "_start") || name.starts_with("__mtn_") {
                errors.push(format!("the export name `{}` is reserved (the module and its glue use it: `memory`, `run`, `liveBytes`, `instantiate`, `_start` and names starting with `__mtn_`); rename the function", name));
                continue;
            }
            let is_async = self.async_fns.contains(key);
            if is_async {
                errors.push(format!("`export async fn {}`: `async` exports arrive with milestone M7 of Phase 15 (Document 21 §9.13)", name));
                continue;
            }
            for (pn, t) in &params {
                if let Err(why) = boundary_kind(t) {
                    errors.push(format!("`export fn {}`: parameter `{}` has the type `{}`, which is not supported yet: {}", name, pn, t, why));
                }
            }
            if let Err(why) = boundary_kind(&ret) {
                errors.push(format!("`export fn {}`: the return type `{}` is not supported yet: {}", name, ret, why));
            }
            self.export_sigs.push(ExportSig { name: name.clone(), params, ret });
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Generates the wrappers (after every Mountain function exists).
    pub(super) fn gen_exports(&mut self) -> R<()> {
        let sigs = self.export_sigs.clone();
        let keys: HashMap<String, String> = self.export_fns.iter().map(|(k, n)| (n.clone(), k.clone())).collect();
        for s in &sigs {
            let key = keys[&s.name].clone();
            self.gen_export_wrapper(&key, s)?;
        }
        Ok(())
    }

    fn gen_export_wrapper(&mut self, key: &str, s: &ExportSig) -> R<()> {
        let i32t = self.context.i32_type();
        let i64t = self.context.i64_type();
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let (callee, params_info) = {
            let i = &self.fns[key];
            (i.val, i.params.clone())
        };
        let rk = boundary_kind(&s.ret).map_err(CgErr)?;
        let ret_is_buf = matches!(rk, BKind::Str | BKind::Arr { .. });
        // ---- the wasm signature
        let mut lls: Vec<BasicMetadataTypeEnum> = Vec::new();
        if ret_is_buf {
            lls.push(ptrt.into());
        }
        let mut kinds = Vec::new();
        for (_, t) in &s.params {
            let k = boundary_kind(t).map_err(CgErr)?;
            match &k {
                BKind::Unit => return Err(CgErr(format!("`export fn {}`: a `()` parameter has no value to pass", s.name))),
                BKind::Bool | BKind::Char | BKind::Int32 { .. } => lls.push(i32t.into()),
                BKind::Int64 { .. } => lls.push(i64t.into()),
                BKind::F32 => lls.push(self.context.f32_type().into()),
                BKind::F64 => lls.push(self.context.f64_type().into()),
                BKind::Str | BKind::Arr { .. } => {
                    lls.push(ptrt.into());
                    lls.push(ut.into());
                }
            }
            kinds.push(k);
        }
        let ft = match &rk {
            BKind::Unit => self.context.void_type().fn_type(&lls, false),
            BKind::Bool | BKind::Char | BKind::Int32 { .. } => i32t.fn_type(&lls, false),
            BKind::Int64 { .. } => i64t.fn_type(&lls, false),
            BKind::F32 => self.context.f32_type().fn_type(&lls, false),
            BKind::F64 => self.context.f64_type().fn_type(&lls, false),
            BKind::Str | BKind::Arr { .. } => self.context.void_type().fn_type(&lls, false),
        };
        let w = self.module.add_function(&format!("__mtn_export_{}", s.name), ft, None);
        w.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-export-name", &s.name));
        // ---- the body
        let alloca_bb = self.context.append_basic_block(w, "entry");
        let body_bb = self.context.append_basic_block(w, "body");
        self.cur_fn = Some(w);
        self.cur_key = format!("__mtn_export_{}", s.name);
        self.cur_sret = None;
        self.alloca_bb = Some(alloca_bb);
        self.dead = false;
        self.position(body_bb);
        let mut idx = 0u32;
        let out = if ret_is_buf {
            idx += 1;
            Some(w.get_nth_param(0).unwrap().into_pointer_value())
        } else {
            None
        };
        let mut vals: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        for (i, (_, t)) in s.params.iter().enumerate() {
            let lt = self.llty(t)?;
            let v: BasicValueEnum<'ctx> = match &kinds[i] {
                BKind::Bool => {
                    let p = w.get_nth_param(idx).unwrap().into_int_value();
                    idx += 1;
                    self.builder.build_int_compare(IntPredicate::NE, p, i32t.const_zero(), "b")?.into()
                }
                BKind::Char => {
                    let p = w.get_nth_param(idx).unwrap();
                    idx += 1;
                    p
                }
                BKind::Int32 { bits, .. } => {
                    let p = w.get_nth_param(idx).unwrap().into_int_value();
                    idx += 1;
                    if *bits < 32 {
                        self.builder.build_int_truncate(p, lt.into_int_type(), "t")?.into()
                    } else {
                        p.into()
                    }
                }
                BKind::Int64 { .. } | BKind::F32 | BKind::F64 => {
                    let p = w.get_nth_param(idx).unwrap();
                    idx += 1;
                    p
                }
                BKind::Str | BKind::Arr { fixed: None, .. } => {
                    let p = w.get_nth_param(idx).unwrap().into_pointer_value();
                    let l = w.get_nth_param(idx + 1).unwrap().into_int_value();
                    idx += 2;
                    // the handle `{ ptr, len, cap = len }`: the glue allocated exactly `len * size` bytes
                    let ht = self.handle_ty();
                    let mut h = ht.get_undef();
                    h = self.builder.build_insert_value(h, p, 0, "h0")?.into_struct_value();
                    h = self.builder.build_insert_value(h, l, 1, "h1")?.into_struct_value();
                    h = self.builder.build_insert_value(h, l, 2, "h2")?.into_struct_value();
                    h.into()
                }
                BKind::Arr { elem, fixed: Some(n) } => {
                    let p = w.get_nth_param(idx).unwrap().into_pointer_value();
                    let l = w.get_nth_param(idx + 1).unwrap().into_int_value();
                    idx += 2;
                    let bad = self.builder.build_int_compare(IntPredicate::NE, l, ut.const_int(*n, false), "badlen")?;
                    self.panic_if(bad, &format!("export `{}`: expected an array of {} elements", s.name, n))?;
                    let slot = self.alloca(lt, "fixed")?;
                    let es = elem_size(elem);
                    if *n > 0 {
                        let bytes = ut.const_int(n * es, false);
                        self.builder.build_memcpy(slot, es as u32, p, es as u32, bytes)?;
                        self.call_dealloc(p, bytes, ut.const_int(es, false))?;
                    }
                    self.builder.build_load(lt, slot, "fixedv")?
                }
                BKind::Unit => unreachable!(),
            };
            vals.push(v.into());
        }
        let _ = params_info;
        // ---- the call
        let ret_lt = if is_unit_like(&s.ret) { None } else { Some(self.llty(&s.ret)?) };
        let (cargs, sret) = self.abi_args(&vals, ret_lt)?;
        let call = self.builder.build_call(callee, &cargs, "")?;
        let result = self.abi_result(call, sret, ret_lt)?;
        // ---- the result
        match (&rk, result) {
            (BKind::Unit, _) => {
                self.builder.build_return(None)?;
            }
            (BKind::Bool, Some(v)) => {
                let z = self.builder.build_int_z_extend(v.into_int_value(), i32t, "z")?;
                self.builder.build_return(Some(&z))?;
            }
            (BKind::Char, Some(v)) | (BKind::Int64 { .. }, Some(v)) | (BKind::F32, Some(v)) | (BKind::F64, Some(v)) => {
                self.builder.build_return(Some(&v))?;
            }
            (BKind::Int32 { bits, signed }, Some(v)) => {
                let v = v.into_int_value();
                let r = if *bits < 32 {
                    if *signed {
                        self.builder.build_int_s_extend(v, i32t, "s")?
                    } else {
                        self.builder.build_int_z_extend(v, i32t, "z")?
                    }
                } else {
                    v
                };
                self.builder.build_return(Some(&r))?;
            }
            (BKind::Str, Some(h)) | (BKind::Arr { fixed: None, .. }, Some(h)) => {
                let out = out.unwrap();
                let h = h.into_struct_value();
                for k in 0..3u32 {
                    let e = self.builder.build_extract_value(h, k, "e")?;
                    let slot = unsafe { self.builder.build_in_bounds_gep(ut, out, &[ut.const_int(k as u64, false)], "o")? };
                    self.builder.build_store(slot, e)?;
                }
                self.builder.build_return(None)?;
            }
            (BKind::Arr { elem, fixed: Some(n) }, Some(v)) => {
                let out = out.unwrap();
                let lt = self.llty(&s.ret)?;
                let es = elem_size(elem);
                let bytes = n * es;
                let (ptr, cap): (BasicValueEnum<'ctx>, u64) = if *n == 0 {
                    (ptrt.const_null().into(), 0)
                } else {
                    let (fa, _) = self.alloc_fns();
                    let b = self.builder.build_call(fa, &[ut.const_int(bytes, false).into(), ut.const_int(es, false).into()], "buf")?;
                    let ValueKind::Basic(b) = b.try_as_basic_value() else { return Err(CgErr("internal: __mtn_alloc result".into())) };
                    let slot = self.alloca(lt, "fixedret")?;
                    self.builder.build_store(slot, v)?;
                    self.builder.build_memcpy(b.into_pointer_value(), es as u32, slot, es as u32, ut.const_int(bytes, false))?;
                    (b, *n)
                };
                let words: [BasicValueEnum<'ctx>; 3] = [ptr, ut.const_int(*n, false).into(), ut.const_int(cap, false).into()];
                for (k, e) in words.iter().enumerate() {
                    let slot = unsafe { self.builder.build_in_bounds_gep(ut, out, &[ut.const_int(k as u64, false)], "o")? };
                    self.builder.build_store(slot, *e)?;
                }
                self.builder.build_return(None)?;
            }
            _ => return Err(CgErr(format!("internal: export `{}` produced no value", s.name))),
        }
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_fn = None;
        Ok(())
    }

    /// Checks every import's types and records its signature (before any code is generated).
    pub(super) fn collect_imports(&mut self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let list = self.import_fns.clone();
        for (key, ns, name) in &list {
            let Some(info) = self.fns.get(key) else { continue };
            let params: Vec<(String, Ty)> = info.params.iter().map(|p| (p.name.clone(), p.ty.clone())).collect();
            let ret = info.ret.clone();
            if self.async_fns.contains(key) {
                errors.push(format!("`import \"js\" async fn {}`: `async` imports arrive with milestone M7 of Phase 15 (Document 21 §9.13)", name));
                continue;
            }
            let obj = ns.strip_prefix("js:").unwrap_or("");
            if matches!(obj, "stdout" | "stderr") {
                errors.push(format!("`import \"{}\"`: the namespace `{}` is reserved for the output callbacks of `instantiate` (Document 21 §9.5); use another name", ns, obj));
                continue;
            }
            let mut ok = true;
            for (pn, t) in &params {
                match boundary_kind(t) {
                    Err(why) => {
                        ok = false;
                        errors.push(format!("`import \"{}\" fn {}`: parameter `{}` has the type `{}`, which is not supported yet: {}", ns, name, pn, t, why));
                    }
                    Ok(BKind::Unit) => {
                        ok = false;
                        errors.push(format!("`import \"{}\" fn {}`: a `()` parameter has no value to pass", ns, name));
                    }
                    Ok(_) => {}
                }
            }
            if let Err(why) = boundary_kind(&ret) {
                ok = false;
                errors.push(format!("`import \"{}\" fn {}`: the return type `{}` is not supported yet: {}", ns, name, ret, why));
            }
            if !ok {
                continue;
            }
            let sig = ImportSig { namespace: ns.clone(), name: name.clone(), params, ret };
            // two declarations of the same host function (in different modules) must agree on the types
            if let Some(prev) = self.import_sigs.iter().find(|s| s.namespace == sig.namespace && s.name == sig.name) {
                let same = prev.ret == sig.ret && prev.params.iter().map(|p| &p.1).eq(sig.params.iter().map(|p| &p.1));
                if !same {
                    errors.push(format!("the host function `{}` of `\"{}\"` is declared twice with different types", sig.name, sig.namespace));
                }
                continue;
            }
            self.import_sigs.push(sig);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// The body of the Mountain function that stands for an `import "js" fn`.
    pub(super) fn gen_import_wrapper(&mut self, w: &FnWork<'a>) -> R<()> {
        let i32t = self.context.i32_type();
        let i64t = self.context.i64_type();
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let (val, params, ret) = {
            let i = &self.fns[&w.key];
            (i.val, i.params.clone(), i.ret.clone())
        };
        let (ns, plain) = {
            let (_, ns, plain) = self.import_fns.iter().find(|(k, _, _)| *k == w.key).cloned().ok_or_else(|| CgErr("internal: unknown import".into()))?;
            (ns, plain)
        };
        let rk = boundary_kind(&ret).map_err(CgErr)?;
        let ret_is_buf = matches!(rk, BKind::Str | BKind::Arr { .. });
        let mut lls: Vec<BasicMetadataTypeEnum> = Vec::new();
        if ret_is_buf {
            lls.push(ptrt.into());
        }
        let mut kinds = Vec::new();
        for p in &params {
            let k = boundary_kind(&p.ty).map_err(CgErr)?;
            match &k {
                BKind::Unit => return Err(CgErr("a `()` parameter has no value to pass".into())),
                BKind::Bool | BKind::Char | BKind::Int32 { .. } => lls.push(i32t.into()),
                BKind::Int64 { .. } => lls.push(i64t.into()),
                BKind::F32 => lls.push(self.context.f32_type().into()),
                BKind::F64 => lls.push(self.context.f64_type().into()),
                BKind::Str | BKind::Arr { .. } => {
                    lls.push(ptrt.into());
                    lls.push(ut.into());
                }
            }
            kinds.push(k);
        }
        let ift = match &rk {
            BKind::Unit => self.context.void_type().fn_type(&lls, false),
            BKind::Bool | BKind::Char | BKind::Int32 { .. } => i32t.fn_type(&lls, false),
            BKind::Int64 { .. } => i64t.fn_type(&lls, false),
            BKind::F32 => self.context.f32_type().fn_type(&lls, false),
            BKind::F64 => self.context.f64_type().fn_type(&lls, false),
            BKind::Str | BKind::Arr { .. } => self.context.void_type().fn_type(&lls, false),
        };
        let sym = format!("__mtn_import_{}_{}", ns.replace(':', "_"), plain);
        let imp = match self.module.get_function(&sym) {
            Some(f) => f,
            None => {
                let f = self.module.add_function(&sym, ift, None);
                f.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-import-module", &ns));
                f.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-import-name", &plain));
                f
            }
        };
        // ---- the Mountain-side function
        self.cur_fn = Some(val);
        self.cur_key = w.key.clone();
        self.cur_self = None;
        let alloca_bb = self.context.append_basic_block(val, "entry");
        let body_bb = self.context.append_basic_block(val, "body");
        self.alloca_bb = Some(alloca_bb);
        self.cur_sret = None;
        self.dead = false;
        self.position(body_bb);
        let mut llidx = 0u32;
        let rlt = if is_unit_like(&ret) { None } else { Some(self.llty(&ret)?) };
        if let Some(rlt) = rlt {
            if self.is_big(rlt) {
                self.cur_sret = Some(val.get_nth_param(0).unwrap().into_pointer_value());
                llidx = 1;
            }
        }
        let mut args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        let mut out_slot = None;
        if ret_is_buf {
            let at = ut.array_type(3);
            let slot = self.alloca(at.into(), "out")?;
            for k in 0..3u64 {
                let p = unsafe { self.builder.build_in_bounds_gep(ut, slot, &[ut.const_int(k, false)], "o")? };
                self.builder.build_store(p, ut.const_zero())?;
            }
            out_slot = Some(slot);
            args.push(slot.into());
        }
        // (ptr, bytes, align) of the buffers to give back after the call
        let mut frees: Vec<(BasicValueEnum<'ctx>, IntValue<'ctx>, u64)> = Vec::new();
        for (i, p) in params.iter().enumerate() {
            let pv = val.get_nth_param(llidx).unwrap();
            llidx += 1;
            let plt = self.llty(&p.ty)?;
            let v = self.abi_param_value(pv, plt)?;
            match &kinds[i] {
                BKind::Bool => args.push(self.builder.build_int_z_extend(v.into_int_value(), i32t, "z")?.into()),
                BKind::Char => args.push(v.into()),
                BKind::Int32 { bits, signed } => {
                    let iv = v.into_int_value();
                    args.push(if *bits < 32 {
                        if *signed {
                            self.builder.build_int_s_extend(iv, i32t, "s")?.into()
                        } else {
                            self.builder.build_int_z_extend(iv, i32t, "z")?.into()
                        }
                    } else {
                        iv.into()
                    });
                }
                BKind::Int64 { .. } | BKind::F32 | BKind::F64 => args.push(v.into()),
                BKind::Str | BKind::Arr { fixed: None, .. } => {
                    let es = match &kinds[i] {
                        BKind::Arr { elem, .. } => elem_size(elem),
                        _ => 1,
                    };
                    let h = v.into_struct_value();
                    let ptr = self.builder.build_extract_value(h, 0, "p")?;
                    let len = self.builder.build_extract_value(h, 1, "l")?;
                    let cap = self.builder.build_extract_value(h, 2, "c")?.into_int_value();
                    args.push(ptr.into());
                    args.push(len.into());
                    let bytes = self.builder.build_int_mul(cap, ut.const_int(es, false), "cb")?;
                    frees.push((ptr, bytes, es));
                }
                BKind::Arr { fixed: Some(n), .. } => {
                    let slot = self.alloca(plt, "fixedarg")?;
                    self.builder.build_store(slot, v)?;
                    args.push(slot.into());
                    args.push(ut.const_int(*n, false).into());
                }
                BKind::Unit => unreachable!(),
            }
        }
        let call = self.builder.build_call(imp, &args, "")?;
        for (ptr, bytes, es) in &frees {
            self.call_dealloc(ptr.into_pointer_value(), *bytes, ut.const_int(*es, false))?;
        }
        let rv = match call.try_as_basic_value() {
            ValueKind::Basic(v) => Some(v),
            ValueKind::Instruction(_) => None,
        };
        match &rk {
            BKind::Unit => {
                self.builder.build_return(None)?;
            }
            BKind::Bool => {
                let b = self.builder.build_int_compare(IntPredicate::NE, rv.unwrap().into_int_value(), i32t.const_zero(), "b")?;
                self.abi_return(b.into())?;
            }
            BKind::Char | BKind::Int64 { .. } | BKind::F32 | BKind::F64 => {
                self.abi_return(rv.unwrap())?;
            }
            BKind::Int32 { bits, .. } => {
                let v = rv.unwrap().into_int_value();
                let tt = self.llty(&ret)?.into_int_type();
                let r: BasicValueEnum<'ctx> = if *bits < 32 { self.builder.build_int_truncate(v, tt, "t")?.into() } else { v.into() };
                self.abi_return(r)?;
            }
            BKind::Str | BKind::Arr { fixed: None, .. } => {
                let slot = out_slot.unwrap();
                let ht = self.handle_ty();
                let mut h = ht.get_undef();
                for k in 0..3u32 {
                    let p = unsafe { self.builder.build_in_bounds_gep(ut, slot, &[ut.const_int(k as u64, false)], "o")? };
                    let lty: BasicTypeEnum<'ctx> = if k == 0 { ptrt.into() } else { ut.into() };
                    let x = self.builder.build_load(lty, p, "x")?;
                    h = self.builder.build_insert_value(h, x, k, "h")?.into_struct_value();
                }
                self.abi_return(h.into())?;
            }
            BKind::Arr { elem, fixed: Some(n) } => {
                // the glue checked the length; copy the elements into the array value and give the buffer back
                let slot = out_slot.unwrap();
                let lt = self.llty(&ret)?;
                let es = elem_size(elem);
                let pp = unsafe { self.builder.build_in_bounds_gep(ut, slot, &[ut.const_int(0, false)], "o")? };
                let ptr = self.builder.build_load(ptrt, pp, "buf")?.into_pointer_value();
                let tmp = self.alloca(lt, "fixedres")?;
                if *n > 0 {
                    let bytes = ut.const_int(n * es, false);
                    self.builder.build_memcpy(tmp, es as u32, ptr, es as u32, bytes)?;
                    self.call_dealloc(ptr, bytes, ut.const_int(es, false))?;
                }
                let v = self.builder.build_load(lt, tmp, "fixedv")?;
                self.abi_return(v)?;
            }
        }
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_sret = None;
        self.cur_fn = None;
        Ok(())
    }
}
