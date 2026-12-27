//! Function values across the wasm boundary (Document 21 §9.12 item 7; Phase 15 milestone M5).
//!
//! Two directions, one memory-image protocol (see `boundary.rs`):
//!  - JS -> Mountain (`export fn f(cb: fn(A) -> R)`): the glue keeps the JS function in a handle table and passes the
//!    handle (`i32`). The wrapper builds a Mountain function value `{thunk, env}`: `env` is a heap block
//!    `{ drop_fn, called, handle }` and the thunk (`__mtn_jsfn_<sig>`) stores its arguments as an image and calls the host
//!    import `mtn_host.callFn(handle, sig, args, out)`; the drop function of `env` calls `mtn_host.releaseFn(handle)`.
//!  - Mountain -> JS (`import "js" fn g(cb: fn(A) -> R)`): the glue gets `(code, env)` and wraps them in a JS function
//!    that calls the exported `__mtn_call_closure(sig, code, env, args, out)`; `sig = -1` drops the closure.
//! `__mtn_call_closure` and the host imports exist only when the module uses function values.

use super::boundary::*;
use super::*;

/// One callback signature (every distinct `fn(A, ..) -> R` of the boundary gets an index).
#[derive(Clone, Debug)]
pub struct CbSig {
    pub ptys: Vec<Ty>,
    pub ret: Ty,
    /// JS literal `{t: <image of the arguments as a tuple>, r: <image of the result>}`
    pub js: String,
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    fn args_struct(&mut self, ptys: &[Ty]) -> R<StructType<'ctx>> {
        let mut fs: Vec<BasicTypeEnum<'ctx>> = Vec::new();
        for t in ptys {
            fs.push(self.llty(t)?);
        }
        Ok(self.context.struct_type(&fs, false))
    }

    /// Registers the signature of a function value (once per distinct type) and returns its index.
    pub(super) fn register_callback(&mut self, ty: &Ty, params: &[BNode], ret: &BNode) -> Result<usize, String> {
        let Ty::Fn(ptys, rty) = ty else { return Err("internal: not a function type".into()) };
        if let Some(i) = self.cb_sigs.iter().position(|s| &Ty::Fn(s.ptys.clone(), Box::new(s.ret.clone())) == ty) {
            return Ok(i);
        }
        let st = self.args_struct(ptys).map_err(|e| e.0)?;
        let mut fs = Vec::new();
        for (i, p) in params.iter().enumerate() {
            let off = self.td.offset_of_element(&st, i as u32).unwrap_or(0);
            fs.push(format!("[{},{}]", off, self.layout_js(p).map_err(|e| e.0)?));
        }
        let (s, a) = if params.is_empty() { (0, 1) } else { (self.td.get_abi_size(&st), (self.td.get_abi_alignment(&st) as u64).max(1)) };
        let r = self.layout_js(ret).map_err(|e| e.0)?;
        let js = format!("{{t:{{k:\"tup\",s:{},a:{},f:[{}]}},r:{}}}", s, a, fs.join(","), r);
        self.cb_sigs.push(CbSig { ptys: ptys.clone(), ret: (**rty).clone(), js });
        Ok(self.cb_sigs.len() - 1)
    }

    fn host_fn(&mut self, name: &str, params: &[BasicMetadataTypeEnum<'ctx>]) -> FunctionValue<'ctx> {
        let sym = format!("__mtn_host_{}", name);
        if let Some(f) = self.module.get_function(&sym) {
            return f;
        }
        let f = self.module.add_function(&sym, self.context.void_type().fn_type(params, false), None);
        f.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-import-module", "mtn_host"));
        f.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-import-name", name));
        f
    }

    fn jsfn_env_ty(&self) -> StructType<'ctx> {
        let ptrt = self.context.ptr_type(AddressSpace::default());
        self.context.struct_type(&[ptrt.into(), self.context.i64_type().into(), self.context.i32_type().into()], false)
    }

    fn jsfn_thunk_decl(&mut self, sig: usize) -> R<FunctionValue<'ctx>> {
        let name = format!("__mtn_jsfn_{}", sig);
        if let Some(f) = self.module.get_function(&name) {
            return Ok(f);
        }
        let (ptys, ret) = (self.cb_sigs[sig].ptys.clone(), self.cb_sigs[sig].ret.clone());
        let fty = self.fn_llty(&ptys, &ret)?;
        Ok(self.module.add_function(&name, fty, None))
    }

    fn jsfn_drop_decl(&mut self) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function("__mtn_jsfn_drop") {
            return f;
        }
        let ptrt = self.context.ptr_type(AddressSpace::default());
        self.module.add_function("__mtn_jsfn_drop", self.context.void_type().fn_type(&[ptrt.into()], false), None)
    }

    /// The Mountain function value that stands for the JS function with handle `handle` (an `i32`).
    pub(super) fn js_fn_value(&mut self, handle: IntValue<'ctx>, sig: usize) -> R<V<'ctx>> {
        let ut = self.usize_ty();
        let et = self.jsfn_env_ty();
        let (fa, _) = self.alloc_fns();
        let size = self.td.get_abi_size(&et);
        let r = self.builder.build_call(fa, &[ut.const_int(size, false).into(), ut.const_int(8, false).into()], "env")?;
        let ValueKind::Basic(p) = r.try_as_basic_value() else { return Err(CgErr("internal: alloc result".into())) };
        let env = p.into_pointer_value();
        let drop_fn = self.jsfn_drop_decl();
        let dp = self.builder.build_struct_gep(et, env, 0, "drop_fn")?;
        self.builder.build_store(dp, drop_fn.as_global_value().as_pointer_value())?;
        let cp = self.builder.build_struct_gep(et, env, 1, "called")?;
        self.builder.build_store(cp, self.context.i64_type().const_zero())?;
        let hp = self.builder.build_struct_gep(et, env, 2, "handle")?;
        self.builder.build_store(hp, handle)?;
        let thunk = self.jsfn_thunk_decl(sig)?;
        self.make_fn_value(thunk.as_global_value().as_pointer_value(), env)
    }

    /// Bodies of the thunks, the drop function, the trampolines and the exported `__mtn_call_closure`.
    pub(super) fn gen_callbacks(&mut self) -> R<()> {
        if self.cb_sigs.is_empty() {
            return Ok(());
        }
        let i32t = self.context.i32_type();
        let ut = self.usize_ty();
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let et = self.jsfn_env_ty();
        // ---- the drop function of a JS-function environment
        {
            let f = self.jsfn_drop_decl();
            let rel = self.host_fn("releaseFn", &[i32t.into()]);
            let bb = self.context.append_basic_block(f, "entry");
            self.builder.position_at_end(bb);
            let env = f.get_nth_param(0).unwrap().into_pointer_value();
            let hp = self.builder.build_struct_gep(et, env, 2, "handle")?;
            let h = self.builder.build_load(i32t, hp, "h")?;
            self.builder.build_call(rel, &[h.into()], "")?;
            let size = self.td.get_abi_size(&et);
            self.call_dealloc(env, ut.const_int(size, false), ut.const_int(8, false))?;
            self.builder.build_return(None)?;
        }
        let call_fn = self.host_fn("callFn", &[i32t.into(), i32t.into(), ptrt.into(), ptrt.into()]);
        let nsig = self.cb_sigs.len();
        let mut tramps = Vec::new();
        for sig in 0..nsig {
            let (ptys, ret) = (self.cb_sigs[sig].ptys.clone(), self.cb_sigs[sig].ret.clone());
            let st = self.args_struct(&ptys)?;
            let rlt = if is_unit_like(&ret) { None } else { Some(self.llty(&ret)?) };
            // ---- thunk: Mountain calls a JS function
            {
                let f = self.jsfn_thunk_decl(sig)?;
                let alloca_bb = self.context.append_basic_block(f, "entry");
                let body_bb = self.context.append_basic_block(f, "body");
                self.cur_fn = Some(f);
                self.alloca_bb = Some(alloca_bb);
                self.cur_sret = None;
                self.dead = false;
                self.position(body_bb);
                let mut base = 0u32;
                if let Some(r) = rlt {
                    if self.is_big(r) {
                        self.cur_sret = Some(f.get_nth_param(0).unwrap().into_pointer_value());
                        base = 1;
                    }
                }
                let env = f.get_nth_param(base).unwrap().into_pointer_value();
                let args = if ptys.is_empty() { ptrt.const_null() } else { self.alloca(st.into(), "args")? };
                for (i, t) in ptys.iter().enumerate() {
                    let lt = self.llty(t)?;
                    let pv = f.get_nth_param(base + 1 + i as u32).unwrap();
                    let v = self.abi_param_value(pv, lt)?;
                    let fp = self.builder.build_struct_gep(st, args, i as u32, "a")?;
                    self.builder.build_store(fp, v)?;
                }
                let out = match rlt {
                    Some(r) => {
                        let o = self.alloca(r, "res")?;
                        self.builder.build_store(o, r.const_zero())?;
                        o
                    }
                    None => ptrt.const_null(),
                };
                let hp = self.builder.build_struct_gep(et, env, 2, "handle")?;
                let h = self.builder.build_load(i32t, hp, "h")?;
                self.builder.build_call(call_fn, &[h.into(), i32t.const_int(sig as u64, false).into(), args.into(), out.into()], "")?;
                // the thunk owns its arguments: the JS side only read them
                for (i, t) in ptys.iter().enumerate() {
                    if self.needs_drop(t) {
                        let fp = self.builder.build_struct_gep(st, args, i as u32, "a")?;
                        self.drop_in_place(fp, t)?;
                    }
                }
                match rlt {
                    Some(r) => {
                        let v = self.builder.build_load(r, out, "r")?;
                        self.abi_return(v)?;
                    }
                    None => {
                        self.builder.build_return(None)?;
                    }
                }
                self.alloca_builder.position_at_end(alloca_bb);
                self.alloca_builder.build_unconditional_branch(body_bb)?;
                self.cur_sret = None;
                self.cur_fn = None;
            }
            // ---- trampoline: JS calls a Mountain closure
            {
                let f = self.module.add_function(&format!("__mtn_cb_{}", sig), self.context.void_type().fn_type(&[ptrt.into(), ptrt.into(), ptrt.into(), ptrt.into()], false), None);
                let alloca_bb = self.context.append_basic_block(f, "entry");
                let body_bb = self.context.append_basic_block(f, "body");
                self.cur_fn = Some(f);
                self.alloca_bb = Some(alloca_bb);
                self.cur_sret = None;
                self.dead = false;
                self.position(body_bb);
                let code = f.get_nth_param(0).unwrap().into_pointer_value();
                let env = f.get_nth_param(1).unwrap();
                let args = f.get_nth_param(2).unwrap().into_pointer_value();
                let out = f.get_nth_param(3).unwrap().into_pointer_value();
                let mut vals: Vec<BasicMetadataValueEnum<'ctx>> = vec![env.into()];
                for (i, t) in ptys.iter().enumerate() {
                    let lt = self.llty(t)?;
                    let fp = self.builder.build_struct_gep(st, args, i as u32, "a")?;
                    vals.push(self.builder.build_load(lt, fp, "arg")?.into());
                }
                let fty = self.fn_llty(&ptys, &ret)?;
                let (vals, sret) = self.abi_args(&vals, rlt)?;
                let call = self.builder.build_indirect_call(fty, code, &vals, "")?;
                if ret == Ty::Never {
                    self.builder.build_unreachable()?;
                } else {
                    if let Some(v) = self.abi_result(call, sret, rlt)? {
                        if rlt.is_some() {
                            self.builder.build_store(out, v)?;
                        }
                    }
                    self.builder.build_return(None)?;
                }
                self.alloca_builder.position_at_end(alloca_bb);
                self.alloca_builder.build_unconditional_branch(body_bb)?;
                self.cur_fn = None;
                tramps.push(f);
            }
        }
        // ---- the exported dispatcher
        let ft = self.context.void_type().fn_type(&[i32t.into(), ptrt.into(), ptrt.into(), ptrt.into(), ptrt.into()], false);
        let w = self.module.add_function("__mtn_call_closure", ft, None);
        w.add_attribute(AttributeLoc::Function, self.context.create_string_attribute("wasm-export-name", "__mtn_call_closure"));
        let entry = self.context.append_basic_block(w, "entry");
        self.builder.position_at_end(entry);
        let sig = w.get_nth_param(0).unwrap().into_int_value();
        let code = w.get_nth_param(1).unwrap();
        let env = w.get_nth_param(2).unwrap().into_pointer_value();
        let args = w.get_nth_param(3).unwrap();
        let out = w.get_nth_param(4).unwrap();
        let drop_bb = self.context.append_basic_block(w, "drop");
        let bad_bb = self.context.append_basic_block(w, "bad");
        let done_bb = self.context.append_basic_block(w, "done");
        let mut cases = Vec::new();
        for (i, t) in tramps.iter().enumerate() {
            let bb = self.context.append_basic_block(w, &format!("sig{}", i));
            self.builder.position_at_end(bb);
            self.builder.build_call(*t, &[code.into(), env.into(), args.into(), out.into()], "")?;
            self.builder.build_unconditional_branch(done_bb)?;
            cases.push((i32t.const_int(i as u64, false), bb));
        }
        cases.push((i32t.const_all_ones(), drop_bb));
        self.builder.position_at_end(entry);
        self.builder.build_switch(sig, bad_bb, &cases)?;
        self.builder.position_at_end(bad_bb);
        self.builder.build_unreachable()?;
        // sig = -1: drop the closure (its environment, when it owns one)
        self.builder.position_at_end(drop_bb);
        let (ld, run) = (self.context.append_basic_block(w, "dld"), self.context.append_basic_block(w, "drun"));
        let nn = self.builder.build_is_not_null(env, "nn")?;
        self.builder.build_conditional_branch(nn, ld, done_bb)?;
        self.builder.position_at_end(ld);
        let df = self.builder.build_load(ptrt, env, "dropfn")?.into_pointer_value();
        let has = self.builder.build_is_not_null(df, "has")?;
        self.builder.build_conditional_branch(has, run, done_bb)?;
        self.builder.position_at_end(run);
        let dt = self.context.void_type().fn_type(&[ptrt.into()], false);
        self.builder.build_indirect_call(dt, df, &[env.into()], "")?;
        self.builder.build_unconditional_branch(done_bb)?;
        self.builder.position_at_end(done_bb);
        self.builder.build_return(None)?;
        Ok(())
    }
}
