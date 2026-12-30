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

use super::boundary::*;
use super::*;

/// One exported function, as the glue generator needs it.
#[derive(Clone, Debug)]
pub struct ExportSig {
    pub name: String,
    pub params: Vec<(String, BNode)>,
    pub ret: BNode,
    /// JS layout descriptors (only for the parameters/result that cross as memory images; empty otherwise)
    pub param_desc: Vec<String>,
    pub ret_desc: String,
    /// `export async fn`: callable from JS as a `Promise` (Document 21 §9.13 item 1); `ret` is the result `T` of the future
    pub is_async: bool,
}

/// One `import "js"` function, as the glue generator needs it.
#[derive(Clone, Debug)]
pub struct ImportSig {
    /// the namespace as written: `"js"` or `"js:console"`
    pub namespace: String,
    /// the name of the wasm import (for the two halves of an `import "js" async fn`: `__js_start_g`, `__js_finish_g`)
    pub name: String,
    /// the name looked up on the JavaScript side (`g` for both halves of an async import)
    pub js_name: String,
    pub role: ImportRole,
    pub params: Vec<(String, BNode)>,
    pub ret: BNode,
    pub param_desc: Vec<String>,
    pub ret_desc: String,
}

/// Which part of an `import "js"` a wasm import is (`import "js" async fn g` is split by `target.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ImportRole {
    Plain,
    /// `__js_start_g(args) -> u32`: calls the JS function and keeps its promise under the returned id
    Start,
    /// `__js_finish_g(id) -> T`: converts the settled value (or the rejection) of request `id`
    Finish,
}

/// What the glue needs to know about a module.
#[derive(Clone, Debug, Default)]
pub struct WasmInterface {
    pub exports: Vec<ExportSig>,
    pub imports: Vec<ImportSig>,
    /// `true` when the module has `fn main` (a binary package); a library has no `run()`
    pub has_main: bool,
    /// TypeScript declarations of the named types (structs, enums) the exports and imports use: (name, text)
    pub decls: Vec<(String, String)>,
    /// JS literals of the callback signatures (`{t, r}`), indexed by `sig`
    pub callbacks: Vec<String>,
    /// the module uses `async` across the boundary (an `export async fn` or an `import "js" async fn`): it has the
    /// extra exports `__mtn_resolve`/`__mtn_reject` and the host imports `armTimer`/`settle` (Document 21 §9.13)
    pub uses_async: bool,
    /// `fn main` is `async` (the glue's `run()` then waits for the end of the program through `settle`)
    pub async_main: bool,
}

/// How a boundary type crosses the boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum BKind {
    Unit,
    Bool,
    Char,
    /// integers up to 32 bits and `usize`/`isize` (wasm32): one `i32`
    Int32 { bits: u32, signed: bool },
    Int64 { signed: bool },
    /// `i128`/`u128`: two `i64` halves as a parameter, a 16-byte memory image as a result
    Int128 { signed: bool },
    F32,
    F64,
    Str,
    /// `[T]` (`None`) or `[T; N]` (`Some(N)`) of a numeric `T`
    Arr { elem: Ty, fixed: Option<u64> },
    /// a function value: an `i32` handle (export) or `(code, env)` (import)
    Fn,
    /// everything else: a memory image (see `boundary.rs`)
    Rich,
}

/// The way `n` crosses the boundary.
pub fn bkind_of(n: &BNode) -> BKind {
    match &n.bt {
        BT::Unit => BKind::Unit,
        BT::Bool => BKind::Bool,
        BT::Char => BKind::Char,
        BT::Int { bits: 128, signed, .. } => BKind::Int128 { signed: *signed },
        BT::Int { bits: 64, signed, .. } => BKind::Int64 { signed: *signed },
        BT::Int { bits, signed, .. } => BKind::Int32 { bits: *bits, signed: *signed },
        BT::F32 => BKind::F32,
        BT::F64 => BKind::F64,
        BT::Str => BKind::Str,
        BT::Arr { elem, fixed } if elem.is_numeric_leaf() => BKind::Arr { elem: elem.ty.clone(), fixed: *fixed },
        BT::Fn { .. } => BKind::Fn,
        _ => BKind::Rich,
    }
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
        let mut decls = Vec::new();
        for s in &self.export_sigs {
            for (_, p) in &s.params {
                collect_decls(p, &mut decls);
            }
            collect_decls(&s.ret, &mut decls);
        }
        for s in &self.import_sigs {
            for (_, p) in &s.params {
                collect_decls(p, &mut decls);
            }
            collect_decls(&s.ret, &mut decls);
        }
        WasmInterface { exports: self.export_sigs.clone(), imports: self.import_sigs.clone(), has_main: self.fns.contains_key("main"), decls, callbacks: self.cb_sigs.iter().map(|s| s.js.clone()).collect(), uses_async: self.uses_async_boundary(), async_main: self.async_main_host() }
    }

    /// `true` when the module has an `export async fn` or an `import "js" async fn`
    pub fn uses_async_boundary(&self) -> bool {
        self.export_sigs.iter().any(|e| e.is_async) || self.import_sigs.iter().any(|i| i.role == ImportRole::Start)
    }

    /// `true` when `fn main` is `async` in a module that uses `async` across the boundary: it then runs as a task and
    /// the program ends through the host (`settle(0, code)`), because it may await promises of the host.
    pub fn async_main_host(&self) -> bool {
        self.uses_async_boundary() && self.fns.get("main").map_or(false, |m| crate::types::future_item(&m.ret).is_some())
    }

    /// Classifies the parameters and the result of a boundary function; layouts for the ones that are memory images.
    fn classify_sig(&mut self, ctx: &str, label: &str, params: &[(String, Ty)], ret: &Ty, errors: &mut Vec<String>) -> Option<(Vec<(String, BNode)>, BNode, Vec<String>, String)> {
        let mut ok = true;
        let mut nodes = Vec::new();
        let mut descs = Vec::new();
        for (pn, t) in params {
            match self.classify_boundary(t, ctx, false) {
                Ok(n) => {
                    let d = if bkind_of(&n) == BKind::Rich || matches!(bkind_of(&n), BKind::Int128 { .. }) {
                        match self.layout_js(&n) {
                            Ok(d) => d,
                            Err(e) => {
                                errors.push(format!("{}: parameter `{}`: {}", label, pn, e.0));
                                ok = false;
                                String::new()
                            }
                        }
                    } else {
                        String::new()
                    };
                    descs.push(d);
                    nodes.push((pn.clone(), n));
                }
                Err(why) => {
                    errors.push(format!("{}: parameter `{}`: {}", label, pn, why));
                    ok = false;
                }
            }
        }
        let rn = match self.classify_boundary(ret, ctx, true) {
            Ok(n) => n,
            Err(why) => {
                errors.push(format!("{}: the result: {}", label, why));
                return None;
            }
        };
        let rd = if bkind_of(&rn) == BKind::Rich || matches!(bkind_of(&rn), BKind::Int128 { .. }) {
            match self.layout_js(&rn) {
                Ok(d) => d,
                Err(e) => {
                    errors.push(format!("{}: the result: {}", label, e.0));
                    return None;
                }
            }
        } else {
            String::new()
        };
        if ok {
            Some((nodes, rn, descs, rd))
        } else {
            None
        }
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
            let ret = if is_async { crate::types::future_item(&ret).unwrap_or(ret) } else { ret };
            let label = if is_async { format!("`export async fn {}`", name) } else { format!("`export fn {}`", name) };
            if let Some((nodes, rn, descs, rd)) = self.classify_sig("`export`", &label, &params, &ret, &mut errors) {
                self.export_sigs.push(ExportSig { name: name.clone(), params: nodes, ret: rn, param_desc: descs, ret_desc: rd, is_async });
            }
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
            if s.is_async {
                self.export_done_fn(s)?;
            }
        }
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
        let callee = self.fns[key].val;
        let rk = bkind_of(&s.ret);
        // an `export async fn` has the hidden first parameter `id` (the call the glue is waiting for) and no result
        let ret_has_out = !s.is_async && matches!(rk, BKind::Str | BKind::Arr { .. } | BKind::Rich | BKind::Int128 { .. });
        // ---- the wasm signature
        let mut lls: Vec<BasicMetadataTypeEnum> = Vec::new();
        if s.is_async {
            lls.push(i32t.into());
        }
        if ret_has_out {
            lls.push(ptrt.into());
        }
        let mut kinds = Vec::new();
        for (_, n) in &s.params {
            let k = bkind_of(n);
            match &k {
                BKind::Unit => return Err(CgErr(format!("`export fn {}`: a `()` parameter has no value to pass", s.name))),
                BKind::Bool | BKind::Char | BKind::Int32 { .. } => lls.push(i32t.into()),
                BKind::Int64 { .. } => lls.push(i64t.into()),
                BKind::Int128 { .. } => {
                    lls.push(i64t.into());
                    lls.push(i64t.into());
                }
                BKind::F32 => lls.push(self.context.f32_type().into()),
                BKind::F64 => lls.push(self.context.f64_type().into()),
                BKind::Str | BKind::Arr { .. } => {
                    lls.push(ptrt.into());
                    lls.push(ut.into());
                }
                BKind::Rich => lls.push(ptrt.into()),
                BKind::Fn => lls.push(i32t.into()),
            }
            kinds.push(k);
        }
        let ft = match &rk {
            _ if s.is_async => self.context.void_type().fn_type(&lls, false),
            BKind::Unit => self.context.void_type().fn_type(&lls, false),
            BKind::Bool | BKind::Char | BKind::Int32 { .. } => i32t.fn_type(&lls, false),
            BKind::Int64 { .. } => i64t.fn_type(&lls, false),
            BKind::F32 => self.context.f32_type().fn_type(&lls, false),
            BKind::F64 => self.context.f64_type().fn_type(&lls, false),
            BKind::Str | BKind::Arr { .. } | BKind::Rich | BKind::Int128 { .. } | BKind::Fn => self.context.void_type().fn_type(&lls, false),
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
        let call_id = if s.is_async {
            idx += 1;
            Some(w.get_nth_param(0).unwrap())
        } else {
            None
        };
        let out = if ret_has_out {
            idx += 1;
            Some(w.get_nth_param(0).unwrap().into_pointer_value())
        } else {
            None
        };
        let mut vals: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        for (i, (_, n)) in s.params.iter().enumerate() {
            let t = &n.ty;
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
                BKind::Int128 { .. } => {
                    let lo = w.get_nth_param(idx).unwrap().into_int_value();
                    let hi = w.get_nth_param(idx + 1).unwrap().into_int_value();
                    idx += 2;
                    let i128t = self.context.i128_type();
                    let lo = self.builder.build_int_z_extend(lo, i128t, "lo")?;
                    let hi = self.builder.build_int_z_extend(hi, i128t, "hi")?;
                    let hi = self.builder.build_left_shift(hi, i128t.const_int(64, false), "hish")?;
                    self.builder.build_or(lo, hi, "i128")?.into()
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
                BKind::Rich => {
                    // a memory image made by the glue: load the value (ownership of every inner buffer moves into it)
                    let p = w.get_nth_param(idx).unwrap().into_pointer_value();
                    idx += 1;
                    let v = self.builder.build_load(lt, p, "img")?;
                    let (size, align) = self.size_align(n)?;
                    self.call_dealloc(p, ut.const_int(size.max(1), false), ut.const_int(align, false))?;
                    v
                }
                BKind::Fn => {
                    let h = w.get_nth_param(idx).unwrap().into_int_value();
                    idx += 1;
                    let BT::Fn { sig, .. } = &n.bt else { unreachable!() };
                    self.js_fn_value(h, *sig)?
                }
                BKind::Unit => unreachable!(),
            };
            vals.push(v.into());
        }
        // ---- the call
        if s.is_async {
            // the async function returns its future; it becomes a task, and `done` hands the result to the glue
            let fut_ty = self.fns[key].ret.clone();
            let ret_lt = Some(self.llty(&fut_ty)?);
            let (cargs, sret) = self.abi_args(&vals, ret_lt)?;
            let call = self.builder.build_call(callee, &cargs, "")?;
            let Some(hdl) = self.abi_result(call, sret, ret_lt)? else { return Err(CgErr("internal: async export future".into())) };
            let item = s.ret.ty.clone();
            let (poll, take, destroy) = (self.fut_poll_fn()?, self.fut_take_fn(&item)?, self.fut_destroy_fn()?);
            let (size, rdrop) = self.task_result_info(&item)?;
            let done = self.export_done_fn(s)?;
            let f = self.get_extern("__mtn_rt_export_async", None, &[ptrt.into(), ptrt.into(), ptrt.into(), ptrt.into(), ut.into(), ptrt.into(), i32t.into(), ptrt.into()], false);
            self.builder.build_call(
                f,
                &[
                    hdl.into(),
                    poll.as_global_value().as_pointer_value().into(),
                    take.as_global_value().as_pointer_value().into(),
                    destroy.as_global_value().as_pointer_value().into(),
                    ut.const_int(size, false).into(),
                    rdrop.into(),
                    call_id.unwrap().into(),
                    done.as_global_value().as_pointer_value().into(),
                ],
                "",
            )?;
            let pump = self.get_extern("__mtn_rt_pump", None, &[], false);
            self.builder.build_call(pump, &[], "")?;
            self.builder.build_return(None)?;
        } else {
            let ret_lt = if is_unit_like(&s.ret.ty) { None } else { Some(self.llty(&s.ret.ty)?) };
            let (cargs, sret) = self.abi_args(&vals, ret_lt)?;
            let call = self.builder.build_call(callee, &cargs, "")?;
            let result = self.abi_result(call, sret, ret_lt)?;
            let plain = self.store_export_result(s, &rk, out, result)?;
            match plain {
                Some(v) => {
                    self.builder.build_return(Some(&v))?;
                }
                None => {
                    self.builder.build_return(None)?;
                }
            }
        }
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_fn = None;
        Ok(())
    }

    /// Converts the result of an export into what the glue reads: the value to `return` for a plain kind, `None` after
    /// the words/image were stored through `out` (the glue's buffer) for the other kinds.
    fn store_export_result(&mut self, s: &ExportSig, rk: &BKind, out: Option<PointerValue<'ctx>>, result: Option<BasicValueEnum<'ctx>>) -> R<Option<BasicValueEnum<'ctx>>> {
        let i32t = self.context.i32_type();
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        Ok(match (rk, result) {
            (BKind::Unit, _) => None,
            (BKind::Bool, Some(v)) => Some(self.builder.build_int_z_extend(v.into_int_value(), i32t, "z")?.into()),
            (BKind::Char, Some(v)) | (BKind::Int64 { .. }, Some(v)) | (BKind::F32, Some(v)) | (BKind::F64, Some(v)) => Some(v),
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
                Some(r.into())
            }
            (BKind::Rich, Some(v)) | (BKind::Int128 { .. }, Some(v)) => {
                // the glue allocated the image; the value (and its buffers) now belong to the glue
                self.builder.build_store(out.unwrap(), v)?;
                None
            }
            (BKind::Str, Some(h)) | (BKind::Arr { fixed: None, .. }, Some(h)) => {
                let out = out.unwrap();
                let h = h.into_struct_value();
                for k in 0..3u32 {
                    let e = self.builder.build_extract_value(h, k, "e")?;
                    let slot = unsafe { self.builder.build_in_bounds_gep(ut, out, &[ut.const_int(k as u64, false)], "o")? };
                    self.builder.build_store(slot, e)?;
                }
                None
            }
            (BKind::Arr { elem, fixed: Some(n) }, Some(v)) => {
                let out = out.unwrap();
                let lt = self.llty(&s.ret.ty)?;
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
                None
            }
            _ => return Err(CgErr(format!("internal: export `{}` produced no value", s.name))),
        })
    }

    /// `void __mtn_export_done_<name>(ptr result, i32 id)` of an `export async fn`: called by the runtime when the task
    /// ends. It moves the result out of the task's slot, converts it as a synchronous export would (into a buffer it
    /// allocates, which the glue reads and gives back) and reports it through `mtn_host.settle(id, ptr)`.
    fn export_done_fn(&mut self, s: &ExportSig) -> R<FunctionValue<'ctx>> {
        let name = format!("__mtn_export_done_{}", s.name);
        if let Some(f) = self.module.get_function(&name) {
            return Ok(f);
        }
        let i32t = self.context.i32_type();
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let rk = bkind_of(&s.ret);
        let fd = self.module.add_function(&name, self.context.void_type().fn_type(&[ptrt.into(), i32t.into()], false), None);
        let alloca_bb = self.context.append_basic_block(fd, "entry");
        let body_bb = self.context.append_basic_block(fd, "body");
        self.cur_fn = Some(fd);
        self.cur_key = name.clone();
        self.cur_sret = None;
        self.alloca_bb = Some(alloca_bb);
        self.dead = false;
        self.position(body_bb);
        let res = fd.get_nth_param(0).unwrap().into_pointer_value();
        let id = fd.get_nth_param(1).unwrap().into_int_value();
        let value = if is_unit_like(&s.ret.ty) { None } else { Some(self.load(res, &s.ret.ty)?) };
        // the buffer the glue reads: 16 bytes for words and plain values, the image for a memory image
        let (bytes, align) = match &rk {
            BKind::Rich | BKind::Int128 { .. } => self.size_align(&s.ret)?,
            _ => (16, 8),
        };
        let buf = if matches!(rk, BKind::Unit) {
            ptrt.const_null()
        } else {
            let (fa, _) = self.alloc_fns();
            let b = self.builder.build_call(fa, &[ut.const_int(bytes.max(1), false).into(), ut.const_int(align, false).into()], "buf")?;
            let ValueKind::Basic(b) = b.try_as_basic_value() else { return Err(CgErr("internal: __mtn_alloc result".into())) };
            b.into_pointer_value()
        };
        let plain = self.store_export_result(s, &rk, Some(buf), value)?;
        if let Some(v) = plain {
            // a plain value: the glue reads it at `buf` in its wasm representation
            self.builder.build_store(buf, v)?;
        }
        let bufi = self.builder.build_ptr_to_int(buf, i32t, "bufi")?;
        let settle = self.get_extern("__mtn_host_settle", None, &[i32t.into(), i32t.into()], false);
        self.builder.build_call(settle, &[id.into(), bufi.into()], "")?;
        self.builder.build_return(None)?;
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_fn = None;
        Ok(fd)
    }

    /// Checks every import's types and records its signature (before any code is generated).
    pub(super) fn collect_imports(&mut self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let list = self.import_fns.clone();
        for (key, ns, name) in &list {
            let Some(info) = self.fns.get(key) else { continue };
            let params: Vec<(String, Ty)> = info.params.iter().map(|p| (p.name.clone(), p.ty.clone())).collect();
            let ret = info.ret.clone();
            let (role, js_name) = if let Some(n) = name.strip_prefix("__js_start_") {
                (ImportRole::Start, n.to_string())
            } else if let Some(n) = name.strip_prefix("__js_finish_") {
                (ImportRole::Finish, n.to_string())
            } else {
                (ImportRole::Plain, name.clone())
            };
            let obj = ns.strip_prefix("js:").unwrap_or("");
            if matches!(obj, "stdout" | "stderr") {
                errors.push(format!("`import \"{}\"`: the namespace `{}` is reserved for the output callbacks of `instantiate` (Document 21 §9.5); use another name", ns, obj));
                continue;
            }
            let Some((nodes, rn, descs, rd)) = self.classify_sig("`import \"js\"`", &format!("`import \"{}\" fn {}`", ns, name), &params, &ret, &mut errors) else { continue };
            let sig = ImportSig { namespace: ns.clone(), name: name.clone(), js_name, role, params: nodes, ret: rn, param_desc: descs, ret_desc: rd };
            // two declarations of the same host function (in different modules) must agree on the types
            if let Some(prev) = self.import_sigs.iter().find(|s| s.namespace == sig.namespace && s.name == sig.name) {
                let same = prev.ret.ty == sig.ret.ty && prev.params.iter().map(|p| &p.1.ty).eq(sig.params.iter().map(|p| &p.1.ty));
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
        let sig = self.import_sigs.iter().find(|s| s.namespace == ns && s.name == plain).cloned().ok_or_else(|| CgErr("internal: import without a signature".into()))?;
        let rk = bkind_of(&sig.ret);
        let ret_has_out = matches!(rk, BKind::Str | BKind::Arr { .. } | BKind::Rich | BKind::Int128 { .. });
        let mut lls: Vec<BasicMetadataTypeEnum> = Vec::new();
        if ret_has_out {
            lls.push(ptrt.into());
        }
        let mut kinds = Vec::new();
        for (_, n) in &sig.params {
            let k = bkind_of(n);
            match &k {
                BKind::Unit => return Err(CgErr("a `()` parameter has no value to pass".into())),
                BKind::Bool | BKind::Char | BKind::Int32 { .. } => lls.push(i32t.into()),
                BKind::Int64 { .. } => lls.push(i64t.into()),
                BKind::Int128 { .. } => {
                    lls.push(i64t.into());
                    lls.push(i64t.into());
                }
                BKind::F32 => lls.push(self.context.f32_type().into()),
                BKind::F64 => lls.push(self.context.f64_type().into()),
                BKind::Str | BKind::Arr { .. } => {
                    lls.push(ptrt.into());
                    lls.push(ut.into());
                }
                BKind::Rich => lls.push(ptrt.into()),
                BKind::Fn => {
                    lls.push(i32t.into());
                    lls.push(i32t.into());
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
            BKind::Str | BKind::Arr { .. } | BKind::Rich | BKind::Int128 { .. } | BKind::Fn => self.context.void_type().fn_type(&lls, false),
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
        if ret_has_out {
            let slot = match &rk {
                BKind::Str | BKind::Arr { .. } => {
                    let at = ut.array_type(3);
                    let slot = self.alloca(at.into(), "out")?;
                    for k in 0..3u64 {
                        let p = unsafe { self.builder.build_in_bounds_gep(ut, slot, &[ut.const_int(k, false)], "o")? };
                        self.builder.build_store(p, ut.const_zero())?;
                    }
                    slot
                }
                _ => {
                    // the glue writes the whole value image into this slot
                    let lt = self.llty(&ret)?;
                    let slot = self.alloca(lt, "outimg")?;
                    self.builder.build_store(slot, lt.const_zero())?;
                    slot
                }
            };
            out_slot = Some(slot);
            args.push(slot.into());
        }
        // (ptr, bytes, align) of the buffers to give back after the call; drop glue calls for rich parameters
        let mut frees: Vec<(BasicValueEnum<'ctx>, IntValue<'ctx>, u64)> = Vec::new();
        let mut drops: Vec<(Ty, PointerValue<'ctx>)> = Vec::new();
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
                BKind::Int128 { .. } => {
                    let iv = v.into_int_value();
                    let i128t = self.context.i128_type();
                    let lo = self.builder.build_int_truncate(iv, i64t, "lo")?;
                    let sh = self.builder.build_right_shift(iv, i128t.const_int(64, false), false, "hish")?;
                    let hi = self.builder.build_int_truncate(sh, i64t, "hi")?;
                    args.push(lo.into());
                    args.push(hi.into());
                }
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
                BKind::Rich => {
                    // the glue reads the value out of this image; Mountain keeps ownership and drops it afterwards
                    let slot = self.alloca(plt, "richarg")?;
                    self.builder.build_store(slot, v)?;
                    args.push(slot.into());
                    if self.needs_drop(&p.ty) {
                        drops.push((p.ty.clone(), slot));
                    }
                }
                BKind::Fn => {
                    // ownership of the closure moves to the JS wrapper (`.free()` drops it)
                    let sv = v.into_struct_value();
                    let code = self.builder.build_extract_value(sv, 0, "code")?.into_pointer_value();
                    let env = self.builder.build_extract_value(sv, 1, "env")?.into_pointer_value();
                    args.push(self.builder.build_ptr_to_int(code, i32t, "c")?.into());
                    args.push(self.builder.build_ptr_to_int(env, i32t, "e")?.into());
                }
                BKind::Unit => unreachable!(),
            }
        }
        let call = self.builder.build_call(imp, &args, "")?;
        for (ptr, bytes, es) in &frees {
            self.call_dealloc(ptr.into_pointer_value(), *bytes, ut.const_int(*es, false))?;
        }
        for (ty, slot) in &drops {
            let g = self.drop_glue(ty)?;
            self.builder.build_call(g, &[(*slot).into()], "")?;
        }
        let rv = match call.try_as_basic_value() {
            ValueKind::Basic(v) => Some(v),
            ValueKind::Instruction(_) => None,
        };
        match &rk {
            BKind::Fn => unreachable!(),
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
            BKind::Rich | BKind::Int128 { .. } => {
                let lt = self.llty(&ret)?;
                let v = self.builder.build_load(lt, out_slot.unwrap(), "img")?;
                self.abi_return(v)?;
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
