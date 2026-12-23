//! Large aggregates (manager's F7, 2026-12-19). A first-class LLVM aggregate value of several hundred kilobytes
//! (`[i32; 65536]` moved into a `Box`, returned from a function, passed by value) makes LLVM's instruction selection
//! crash. Aggregates larger than `BIG_AGG_BYTES` therefore never exist as SSA values in the finished IR:
//!
//! * **ABI** (done while generating, see `abi_*` in `codegen.rs`): a big parameter is passed as a pointer to a copy
//!   made by the caller, a big result is written through a hidden first `sret` pointer.
//! * **This pass** (run once, after generation): every remaining SSA value of a big aggregate type — the result of a
//!   `load`, `insertvalue` or `extractvalue`, or a constant — gets a stack temporary, and the instructions that
//!   consume it become `llvm.memmove` (memcpy that tolerates overlap) / element stores. Aggregates of at most `BIG_AGG_BYTES` are not touched, so the
//!   code of ordinary programs is exactly what it was.

use super::*;
use inkwell::llvm_sys::core::{LLVMGetIndices, LLVMGetNumIndices, LLVMGetOperand, LLVMGetTypeKind, LLVMTypeOf};
use inkwell::llvm_sys::LLVMTypeKind;
use inkwell::llvm_sys::prelude::LLVMValueRef;
use inkwell::values::{AnyValue, AsValueRef, BasicValue, InstructionOpcode, InstructionValue};
use inkwell::values::Operand;

/// Aggregates bigger than this many bytes (ABI size) are kept in memory (1 KiB).
pub(super) const BIG_AGG_BYTES: u64 = 1024;

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    pub(super) fn is_big(&self, t: BasicTypeEnum<'ctx>) -> bool {
        (t.is_array_type() || t.is_struct_type()) && t.is_sized() && self.td.get_abi_size(&t) > BIG_AGG_BYTES
    }

    /// The function type for an ordinary Mountain function: big parameters become pointers and a big result a
    /// leading `sret` pointer.
    pub(super) fn abi_fn_type(&self, ret: Option<BasicTypeEnum<'ctx>>, ps: &[BasicMetadataTypeEnum<'ctx>]) -> inkwell::types::FunctionType<'ctx> {
        let ptr = self.context.ptr_type(AddressSpace::default());
        let mut out: Vec<BasicMetadataTypeEnum<'ctx>> = Vec::new();
        let big_ret = ret.map(|r| self.is_big(r)).unwrap_or(false);
        if big_ret {
            out.push(ptr.into());
        }
        for p in ps {
            let b = match p {
                BasicMetadataTypeEnum::ArrayType(t) => Some(BasicTypeEnum::ArrayType(*t)),
                BasicMetadataTypeEnum::StructType(t) => Some(BasicTypeEnum::StructType(*t)),
                _ => None,
            };
            match b {
                Some(t) if self.is_big(t) => out.push(ptr.into()),
                _ => out.push(*p),
            }
        }
        match ret {
            Some(r) if !big_ret => r.fn_type(&out, false),
            _ => self.context.void_type().fn_type(&out, false),
        }
    }

    /// Call side: copies big arguments into temporaries (passed by pointer) and prepares the `sret` slot.
    pub(super) fn abi_args(&mut self, vals: &[BasicMetadataValueEnum<'ctx>], ret: Option<BasicTypeEnum<'ctx>>) -> R<(Vec<BasicMetadataValueEnum<'ctx>>, Option<PointerValue<'ctx>>)> {
        let mut out: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        let mut sret = None;
        if let Some(r) = ret {
            if self.is_big(r) {
                let slot = self.alloca(r, "sret")?;
                self.fresh_slots.insert(slot.as_value_ref() as usize);
                out.push(slot.into());
                sret = Some(slot);
            }
        }
        for v in vals {
            let bv: Option<BasicValueEnum<'ctx>> = (*v).try_into().ok();
            match bv {
                Some(bv) if self.is_big(bv.get_type()) => {
                    // a value just loaded from a fresh `sret` temporary: pass that temporary on
                    if let Some(ld) = bv.as_instruction_value() {
                        if ld.get_opcode() == InstructionOpcode::Load {
                            if let Some(Operand::Value(BasicValueEnum::PointerValue(src))) = ld.get_operand(0) {
                                if self.fresh_slots.remove(&(src.as_value_ref() as usize)) {
                                    out.push(src.into());
                                    continue;
                                }
                            }
                        }
                    }
                    let tmp = self.alloca(bv.get_type(), "bigarg")?;
                    self.builder.build_store(tmp, bv)?;
                    out.push(tmp.into());
                }
                _ => out.push(*v),
            }
        }
        Ok((out, sret))
    }

    /// Call side: the value of a call made with `abi_args`.
    pub(super) fn abi_result(&mut self, call: inkwell::values::CallSiteValue<'ctx>, sret: Option<PointerValue<'ctx>>, ret: Option<BasicTypeEnum<'ctx>>) -> R<Option<BasicValueEnum<'ctx>>> {
        if let (Some(slot), Some(r)) = (sret, ret) {
            return Ok(Some(self.builder.build_load(r, slot, "bigret")?));
        }
        Ok(match call.try_as_basic_value() {
            ValueKind::Basic(v) => Some(v),
            ValueKind::Instruction(_) => None,
        })
    }

    /// Callee side: the value of a parameter (`pv` is a pointer when its type is big).
    pub(super) fn abi_param_value(&mut self, pv: BasicValueEnum<'ctx>, lt: BasicTypeEnum<'ctx>) -> R<BasicValueEnum<'ctx>> {
        if self.is_big(lt) {
            return Ok(self.builder.build_load(lt, pv.into_pointer_value(), "bigparam")?);
        }
        Ok(pv)
    }

    /// Callee side: `return v` (through the `sret` pointer when the result is big).
    pub(super) fn abi_return(&mut self, v: BasicValueEnum<'ctx>) -> R<()> {
        if let Some(slot) = self.cur_sret {
            self.builder.build_store(slot, v)?;
            self.builder.build_return(None)?;
        } else {
            self.builder.build_return(Some(&v))?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------------------------------------------------
    // the pass
    // ---------------------------------------------------------------------------------------------------------

    pub(super) fn lower_big_aggregates(&mut self) -> R<()> {
        let mut f = self.module.get_first_function();
        while let Some(func) = f {
            if func.count_basic_blocks() > 0 {
                self.lower_big_in(func)?;
            }
            f = func.get_next_function();
        }
        Ok(())
    }

    /// Is the LLVM value `v` of a big aggregate type? Works on the raw reference because inkwell's safe wrappers
    /// panic on token-typed values (coroutine intrinsics).
    fn raw_is_big(&self, v: LLVMValueRef) -> bool {
        if v.is_null() {
            return false;
        }
        unsafe {
            let ty = LLVMTypeOf(v);
            match LLVMGetTypeKind(ty) {
                LLVMTypeKind::LLVMArrayTypeKind => self.is_big(inkwell::types::ArrayType::new(ty).into()),
                LLVMTypeKind::LLVMStructTypeKind => self.is_big(inkwell::types::StructType::new(ty).into()),
                _ => false,
            }
        }
    }

    fn raw_operand_big(&self, i: InstructionValue<'ctx>, k: u32) -> bool {
        self.raw_is_big(unsafe { LLVMGetOperand(i.as_value_ref(), k) })
    }

    fn is_big_value(&self, v: BasicValueEnum<'ctx>) -> bool {
        self.is_big(v.get_type())
    }

    fn lower_big_in(&mut self, func: FunctionValue<'ctx>) -> R<()> {
        // gather first: the pass inserts and (later) erases instructions
        let mut insts: Vec<InstructionValue<'ctx>> = Vec::new();
        for bb in func.get_basic_blocks() {
            let mut i = bb.get_first_instruction();
            while let Some(x) = i {
                insts.push(x);
                i = x.get_next_instruction();
            }
        }
        // cheap exit: nothing in this function involves a big aggregate
        let involves = insts.iter().any(|i| self.raw_is_big(i.as_value_ref()) || (0..i.get_num_operands()).any(|k| self.raw_operand_big(*i, k)));
        if !involves {
            return Ok(());
        }
        let entry = func.get_first_basic_block().unwrap();
        let eb = self.context.create_builder();
        match entry.get_first_instruction() {
            Some(i) => eb.position_before(&i),
            None => eb.position_at_end(entry),
        }
        let b = self.context.create_builder();
        let mut loc: HashMap<usize, PointerValue<'ctx>> = HashMap::new();
        let mut aliased: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let idx_of: HashMap<usize, usize> = insts.iter().enumerate().map(|(i, x)| (x.as_value_ref() as usize, i)).collect();
        let mut stores: Vec<InstructionValue<'ctx>> = Vec::new();
        let mut producers: Vec<InstructionValue<'ctx>> = Vec::new();
        let usz = self.usize_ty();

        for inst in &insts {
            let inst = *inst;
            b.position_before(&inst);
            let res_big = self.raw_is_big(inst.as_value_ref());
            let res_ty = if res_big { basic_of(inst.get_type()) } else { None };
            match inst.get_opcode() {
                InstructionOpcode::Load if res_big && inst.get_first_use().is_none() => {
                    producers.push(inst); // nothing uses it (its slot was passed on directly)
                }
                InstructionOpcode::Load if res_big => {
                    let t = res_ty.unwrap();
                    let Some(Operand::Value(p)) = inst.get_operand(0) else { return bad("load") };
                    if self.copy_only_use(&insts, idx_of[&(inst.as_value_ref() as usize)], inst) {
                        // the value is only copied once, soon, with nothing written in between: read the source
                        // directly (no temporary, no extra stack)
                        loc.insert(inst.as_value_ref() as usize, p.into_pointer_value());
                        aliased.insert(inst.as_value_ref() as usize);
                    } else {
                        let tmp = eb.build_alloca(t, "bigtmp")?;
                        self.big_copy(&b, tmp, p.into_pointer_value(), t, usz)?;
                        loc.insert(inst.as_value_ref() as usize, tmp);
                    }
                    producers.push(inst);
                }
                InstructionOpcode::Store => {
                    if self.raw_operand_big(inst, 0) {
                        let Some(Operand::Value(v)) = inst.get_operand(0) else { return bad("store") };
                        let Some(Operand::Value(dst)) = inst.get_operand(1) else { return bad("store") };
                        let t = v.get_type();
                        let src = self.big_loc(&b, &eb, &mut loc, v)?;
                        self.big_copy(&b, dst.into_pointer_value(), src, t, usz)?;
                        stores.push(inst);
                    }
                }
                InstructionOpcode::InsertValue if res_big => {
                    let t = res_ty.unwrap();
                    let Some(Operand::Value(agg)) = inst.get_operand(0) else { return bad("insertvalue") };
                    let Some(Operand::Value(elem)) = inst.get_operand(1) else { return bad("insertvalue") };
                    let idx = indices_of(inst);
                    let single_use = single_use_of(agg);
                    let tmp = if single_use && loc.contains_key(&(agg.as_value_ref() as usize)) && !aliased.contains(&(agg.as_value_ref() as usize)) {
                        loc[&(agg.as_value_ref() as usize)]
                    } else {
                        let tmp = eb.build_alloca(t, "bigtmp")?;
                        if !is_undef(agg) {
                            let src = self.big_loc(&b, &eb, &mut loc, agg)?;
                            self.big_copy(&b, tmp, src, t, usz)?;
                        }
                        tmp
                    };
                    let gep = self.gep_path(&b, t, tmp, &idx)?;
                    if self.is_big_value(elem) {
                        let src = self.big_loc(&b, &eb, &mut loc, elem)?;
                        self.big_copy(&b, gep, src, elem.get_type(), usz)?;
                    } else {
                        b.build_store(gep, elem)?;
                    }
                    loc.insert(inst.as_value_ref() as usize, tmp);
                    producers.push(inst);
                }
                InstructionOpcode::Select if res_big => {
                    // select between two big values: select between their two LOCATIONS, copy once at the use.
                    // The result is marked as aliased because it stands for one of two slots that other values may
                    // still use, so an `insertvalue` on it must copy first.
                    let Some(Operand::Value(cond)) = inst.get_operand(0) else { return bad("select") };
                    let Some(Operand::Value(a)) = inst.get_operand(1) else { return bad("select") };
                    let Some(Operand::Value(c)) = inst.get_operand(2) else { return bad("select") };
                    let la = self.big_loc(&b, &eb, &mut loc, a)?;
                    let lc = self.big_loc(&b, &eb, &mut loc, c)?;
                    let sel = b.build_select(cond.into_int_value(), la, lc, "bigsel")?;
                    loc.insert(inst.as_value_ref() as usize, sel.into_pointer_value());
                    aliased.insert(inst.as_value_ref() as usize);
                    producers.push(inst);
                }
                InstructionOpcode::ExtractValue => {
                    if self.raw_operand_big(inst, 0) {
                        let Some(Operand::Value(agg)) = inst.get_operand(0) else { return bad("extractvalue") };
                        let idx = indices_of(inst);
                        let src = self.big_loc(&b, &eb, &mut loc, agg)?;
                        let gep = self.gep_path(&b, agg.get_type(), src, &idx)?;
                        let t = basic_of(inst.get_type()).ok_or_else(|| CgErr("internal: extractvalue without a type".into()))?;
                        if res_big {
                            let tmp = eb.build_alloca(t, "bigtmp")?;
                            self.big_copy(&b, tmp, gep, t, usz)?;
                            loc.insert(inst.as_value_ref() as usize, tmp);
                        } else {
                            let ld = b.build_load(t, gep, "ex")?;
                            let li = ld.as_instruction_value().ok_or_else(|| CgErr("internal: load is not an instruction".into()))?;
                            inst.replace_all_uses_with(&li);
                        }
                        producers.push(inst);
                    }
                }
                _ if res_big => return bad(&format!("{:?}", inst.get_opcode())),
                _ => {
                    // any other consumer of a big value (call argument, return, phi, select…) must not exist
                    for k in 0..inst.get_num_operands() {
                        if self.raw_operand_big(inst, k) {
                            return bad(&format!("{:?}", inst.get_opcode()));
                        }
                    }
                }
            }
        }
        for s in stores {
            s.erase_from_basic_block();
        }
        for p in producers.into_iter().rev() {
            p.erase_from_basic_block();
        }
        Ok(())
    }

    /// `load` at `insts[at]` has exactly one use, which is the stored value of a `store` or the inserted element of
    /// an `insertvalue` in the same block, and nothing between the two can write memory (no store, no call other
    /// than `__mtn_alloc`).
    fn copy_only_use(&self, insts: &[InstructionValue<'ctx>], at: usize, load: InstructionValue<'ctx>) -> bool {
        let Some(u) = load.get_first_use() else { return false };
        if u.get_next_use().is_some() {
            return false;
        }
        let inkwell::values::AnyValueEnum::InstructionValue(user) = u.get_user() else { return false };
        let key = load.as_value_ref() as usize;
        let ok_user = match user.get_opcode() {
            InstructionOpcode::Store => matches!(user.get_operand(0), Some(Operand::Value(v)) if v.as_value_ref() as usize == key),
            InstructionOpcode::InsertValue => matches!(user.get_operand(1), Some(Operand::Value(v)) if v.as_value_ref() as usize == key),
            _ => false,
        };
        if !ok_user || user.get_parent() != load.get_parent() {
            return false;
        }
        let mut k = at + 1;
        while k < insts.len() {
            let i = insts[k];
            if i.as_value_ref() == user.as_value_ref() {
                return true;
            }
            match i.get_opcode() {
                InstructionOpcode::Store | InstructionOpcode::AtomicRMW | InstructionOpcode::AtomicCmpXchg | InstructionOpcode::Fence | InstructionOpcode::Invoke => return false,
                InstructionOpcode::Call => {
                    let n = i.get_num_operands();
                    let callee_is_alloc = n > 0 && matches!(i.get_operand(n - 1), Some(Operand::Value(BasicValueEnum::PointerValue(p))) if p.get_name().to_string_lossy() == "__mtn_alloc");
                    if !callee_is_alloc {
                        return false;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        false
    }

    /// The stack location that holds the big value `v` (created at the current position for constants).
    fn big_loc(&mut self, b: &Builder<'ctx>, eb: &Builder<'ctx>, loc: &mut HashMap<usize, PointerValue<'ctx>>, v: BasicValueEnum<'ctx>) -> R<PointerValue<'ctx>> {
        if let Some(p) = loc.get(&(v.as_value_ref() as usize)) {
            return Ok(*p);
        }
        let t = v.get_type();
        let tmp = eb.build_alloca(t, "bigtmp")?;
        if is_undef(v) {
            return Ok(tmp);
        }
        let printed = v.print_to_string().to_string();
        if printed.trim_end().ends_with("zeroinitializer") {
            let size = self.usize_ty().const_int(self.td.get_abi_size(&t), false);
            b.build_memset(tmp, self.td.get_abi_alignment(&t).max(1), self.context.i8_type().const_zero(), size).map_err(|e| CgErr(e.to_string()))?;
            return Ok(tmp);
        }
        if v.as_value_ref().is_null() || !is_constant(v) {
            return bad("a big aggregate value that is neither a load, an insertvalue nor a constant");
        }
        // any other constant: a private constant global, copied
        let g = self.module.add_global(t, None, "bigconst");
        g.set_initializer(&v);
        g.set_constant(true);
        g.set_linkage(inkwell::module::Linkage::Private);
        let usz = self.usize_ty();
        self.big_copy(b, tmp, g.as_pointer_value(), t, usz)?;
        Ok(tmp)
    }

    fn big_copy(&self, b: &Builder<'ctx>, dst: PointerValue<'ctx>, src: PointerValue<'ctx>, t: BasicTypeEnum<'ctx>, usz: IntType<'ctx>) -> R<()> {
        let size = usz.const_int(self.td.get_abi_size(&t), false);
        let al = self.td.get_abi_alignment(&t).max(1);
        b.build_memmove(dst, al, src, al, size).map_err(|e| CgErr(e.to_string()))?;
        Ok(())
    }

    fn gep_path(&self, b: &Builder<'ctx>, t: BasicTypeEnum<'ctx>, base: PointerValue<'ctx>, idx: &[u32]) -> R<PointerValue<'ctx>> {
        let i32t = self.context.i32_type();
        let mut path = vec![i32t.const_zero()];
        for i in idx {
            path.push(i32t.const_int(*i as u64, false));
        }
        Ok(unsafe { b.build_in_bounds_gep(t, base, &path, "bigfield")? })
    }
}

fn bad<T>(what: &str) -> R<T> {
    Err(CgErr(format!("internal: a large aggregate value reaches `{}`, which the large-aggregate lowering does not handle", what)))
}

fn indices_of(inst: InstructionValue<'_>) -> Vec<u32> {
    unsafe {
        let n = LLVMGetNumIndices(inst.as_value_ref());
        let p = LLVMGetIndices(inst.as_value_ref());
        (0..n as usize).map(|i| *p.add(i)).collect()
    }
}

fn is_undef(v: BasicValueEnum<'_>) -> bool {
    match v {
        BasicValueEnum::ArrayValue(a) => a.is_undef(),
        BasicValueEnum::StructValue(s) => s.is_undef(),
        _ => false,
    }
}

fn is_constant(v: BasicValueEnum<'_>) -> bool {
    match v {
        BasicValueEnum::ArrayValue(a) => a.is_const(),
        BasicValueEnum::StructValue(s) => s.is_const(),
        _ => false,
    }
}

fn single_use_of(v: BasicValueEnum<'_>) -> bool {
    let first = match v {
        BasicValueEnum::ArrayValue(a) => a.get_first_use(),
        BasicValueEnum::StructValue(s) => s.get_first_use(),
        _ => None,
    };
    matches!(first, Some(u) if u.get_next_use().is_none())
}

/// The basic type of an instruction's result, `None` for `void`, labels, tokens (coroutine intrinsics) and such
/// (`BasicTypeEnum::try_from` panics on a token type).
fn basic_of(t: inkwell::types::AnyTypeEnum<'_>) -> Option<BasicTypeEnum<'_>> {
    use inkwell::types::AnyTypeEnum as A;
    match t {
        A::ArrayType(x) => Some(x.into()),
        A::FloatType(x) => Some(x.into()),
        A::IntType(x) => Some(x.into()),
        A::PointerType(x) => Some(x.into()),
        A::StructType(x) => Some(x.into()),
        A::VectorType(x) => Some(x.into()),
        _ => None,
    }
}
