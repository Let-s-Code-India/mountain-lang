//! LLVM IR generation (Phase 10; Document 17 §6, Document 25 §2.3 Phase 10).
//!
//! Input: the (already desugared, see `desugar.rs`) program plus the type
//! checker's per-expression type table (`TypeChecker::expr_types`). Output: an
//! LLVM `Module`. The IR is **target-agnostic**: nothing here names a CPU. The
//! only target facts used are the data layout / pointer width, taken from the
//! `TargetMachine` the caller supplies, so Phase 15 can reuse this module for
//! `wasm32` by passing a different machine (Document 17 §7, Document 21 §2).
//!
//! Supported (Phases 1-9 features, Document 25 Phase 10): non-generic
//! functions, every primitive numeric type, `bool`, `char`, arithmetic /
//! comparison / bitwise / short-circuit operators, `as` casts, `if`, `match`,
//! `loop`/`while`/`do-while`/`for` over ranges with labels, structs, enums
//! (tagged unions), tuples, `Option`/`Result`, `?`, `panic`, `assert`,
//! `ensure`, overflow / divide-by-zero panics. Everything else yields an error
//! of the form "... not yet supported by codegen — Phase N" -- never a crash
//! and never a silent miscompile.
//!
//! Value representation: every Mountain value is a first-class LLVM value
//! (structs/tuples/enums by value); every local lives in an `alloca` in the
//! function's entry block (LLVM's `mem2reg` promotes them). `()` and `!` are
//! the empty struct `{}`. A function returning `()`/`!` is a `void` function.
//! Enums are `{ i32 tag, [N x i64] payload }`; variant fields are stored
//! through the payload pointer as a per-variant struct.
//!
//! FLAGGED (needs owner sign-off, see PROGRESS.md): until the std prelude
//! exists (Phase 16) `print`/`println`/`eprint`/`eprintln` are compiler-known
//! intrinsics for integers, floats, `bool`, `char` and string values, lowered
//! to libc `dprintf`; a `String` is a static `{ptr, len}` view (no heap, no
//! concatenation, no `Display` trait).

use crate::ast::*;
use crate::types::{builtin_variants, resolve_type, Ty};
use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::basic_block::BasicBlock;
use inkwell::builder::{Builder, BuilderError};
use inkwell::context::Context;
use inkwell::intrinsics::Intrinsic;
use inkwell::module::Module;
use inkwell::targets::TargetData;
use inkwell::types::{BasicMetadataTypeEnum, BasicType, BasicTypeEnum, IntType, StructType};
use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum, FunctionValue, IntValue, PointerValue, ValueKind};
use inkwell::{AddressSpace, FloatPredicate, IntPredicate};
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Release semantics (Document 5 §2.1): integer overflow wraps and
    /// `assert` is stripped. Debug (default): overflow panics.
    pub release: bool,
}

/// A codegen failure (always a clear, user-facing message).
#[derive(Debug)]
pub struct CgErr(pub String);

impl From<BuilderError> for CgErr {
    fn from(e: BuilderError) -> Self {
        CgErr(format!("internal codegen error: {}", e))
    }
}

type R<T> = Result<T, CgErr>;
type V<'ctx> = BasicValueEnum<'ctx>;

fn unsupported<T>(what: &str, phase: u32) -> R<T> {
    Err(CgErr(format!("{} is not yet supported by codegen — Phase {}", what, phase)))
}

/// How a parameter is passed (Document 10 §2, Document 6 §3).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum PMode {
    /// By value (also `move`): the callee owns the value.
    Value,
    /// `borrow` (false) / `borrow mut` (true): an opaque pointer to the caller's value.
    Ref(bool),
    /// `...name: T` (Document 10 §2.3): a stack-backed slice view `&[T]` of the extra arguments.
    Variadic,
}

#[derive(Clone)]
pub(crate) struct ParamInfo<'a> {
    pub name: String,
    /// The declared type; for `Ref` the pointee, for `Variadic` the element type.
    pub ty: Ty,
    pub mode: PMode,
    pub default: Option<&'a Expr>,
}

pub(crate) struct FnInfo<'ctx, 'a> {
    val: FunctionValue<'ctx>,
    /// Parameters excluding `self`.
    params: Vec<ParamInfo<'a>>,
    ret: Ty,
    /// `Some` for methods: how `self` is passed (`Value`, or `Ref(mutable)`).
    self_kind: Option<PMode>,
}

/// Where a tail call stores a re-bound argument (Doc 10 §6): the parameter's
/// stack slot, or (for `borrow` parameters, whose local IS the caller's pointer)
/// a phi node at the top of the function's `tail_loop` block: the entry edge
/// supplies the incoming pointer, every tail call adds an edge with the new one.
#[derive(Clone)]
pub(crate) enum TailSlot<'ctx> {
    Slot(PointerValue<'ctx>),
    Phi(inkwell::values::PhiValue<'ctx>),
}

/// One function body to generate (free function or `impl` method).
struct FnWork<'a> {
    key: String,
    decl: &'a FnDecl,
    self_ty: Option<Ty>,
    /// an `export fn` of the root package: the plain export name
    export: Option<String>,
}

struct EnumLayout<'ctx> {
    llty: StructType<'ctx>,
    variants: Vec<StructType<'ctx>>,
}

struct LoopCtx<'ctx> {
    label: Option<String>,
    break_bb: BasicBlock<'ctx>,
    continue_bb: BasicBlock<'ctx>,
    result: Option<(PointerValue<'ctx>, Ty)>,
    /// `drop_frames.len()` when the loop was entered: frames above it belong to the loop body.
    frames: usize,
}

struct Bind<'ctx> {
    name: String,
    ptr: PointerValue<'ctx>,
    ty: Ty,
}

pub struct Codegen<'ctx, 'a> {
    context: &'ctx Context,
    pub module: Module<'ctx>,
    builder: Builder<'ctx>,
    alloca_builder: Builder<'ctx>,
    rt_builder: Builder<'ctx>,
    td: TargetData,
    types: &'a HashMap<usize, Ty>,
    opts: Options,

    structs: HashMap<String, (Vec<(String, Ty)>, bool)>,
    /// `@pack` (zero padding) / `@align(N)` of a struct: `(packed, alignment)` (Document 13 §4).
    struct_layout: HashMap<String, (bool, u64)>,
    /// Field addresses inside a packed struct: loads/stores through them are emitted with alignment 1.
    packed_ptrs: std::collections::HashSet<usize>,
    enums: HashMap<String, Vec<(String, Vec<Ty>)>>,
    fns: HashMap<String, FnInfo<'ctx, 'a>>,
    /// (type name, method name) -> function keys, inherent methods first.
    methods: HashMap<(String, String), Vec<String>>,
    consts: HashMap<String, (&'a Expr, Ty)>,
    /// (type, `Trait<Args>` label, method) -> function key, for impls of generic traits
    /// (`impl From<Feet> for Meters`, Document 11 §2; `impl Convert<f64> for i32`).
    trait_impls: HashMap<(String, String, String), String>,
    /// Which impl of a generic trait each call resolved to (from the type checker).
    choices: &'a HashMap<usize, String>,
    statics: HashMap<String, (PointerValue<'ctx>, Ty)>,
    const_depth: u32,
    /// The concrete type `Self` stands for while generating an `impl` method.
    cur_self: Option<Ty>,
    enum_layouts: HashMap<String, EnumLayout<'ctx>>,
    strings: HashMap<Vec<u8>, PointerValue<'ctx>>,

    // per-function state
    cur_fn: Option<FunctionValue<'ctx>>,
    alloca_bb: Option<BasicBlock<'ctx>>,
    ret_ty: Ty,
    locals: Vec<HashMap<String, (PointerValue<'ctx>, Ty)>>,
    loops: Vec<LoopCtx<'ctx>>,
    /// `match` expressions (by address) matched through a reference: owning bindings are `&T` (types.rs).
    by_ref_matches: std::collections::HashSet<usize>,
    cur_match_by_ref: bool,
    /// Expressions the checker coerced to a trait object: (source type, target type).
    dyn_coercions: HashMap<usize, (Ty, Ty)>,
    /// Trait name -> its methods in declaration order (the vtable slots).
    trait_defs: HashMap<String, Vec<dynamic::TraitMethod>>,
    /// Type-parameter names of generic traits (`trait Source<T>` -> `["T"]`), for `dyn Source<i32>`.
    trait_generics: HashMap<String, Vec<String>>,
    /// (implementing type, trait, method) -> function key.
    trait_impl_keys: HashMap<(String, String, String), String>,
    vtables: HashMap<String, PointerValue<'ctx>>,
    drop_frames: Vec<drops::DropFrame<'ctx>>,
    drop_glues: HashMap<String, FunctionValue<'ctx>>,
    dead: bool,
    block_counter: usize,
    /// Tail-call state of the function being generated (Document 10 §6).
    cur_key: String,
    /// The hidden result pointer of the function being generated when its result is a big aggregate (`bigagg.rs`).
    cur_sret: Option<PointerValue<'ctx>>,
    /// `(function key, plain name)` of the `export fn`s of the root package (Document 21 §9.3)
    export_fns: Vec<(String, String)>,
    export_sigs: Vec<ExportSig>,
    /// `pub`-ness of every struct/enum and of each struct field (for the boundary types of Phase 15 M5)
    type_vis: HashMap<String, (Visibility, Vec<Visibility>)>,
    import_fns: Vec<(String, String, String)>,
    import_sigs: Vec<ImportSig>,
    /// function-value signatures of the boundary (callbacks, `callback.rs`)
    cb_sigs: Vec<callback::CbSig>,
    /// keys of the `async fn`s (an exported one gets the promise wrapper)
    async_fns: std::collections::HashSet<String>,
    /// `sret` temporaries that nothing else refers to: a big argument loaded from one is passed on directly.
    fresh_slots: std::collections::HashSet<usize>,
    tail_calls: std::collections::HashSet<usize>,
    tail_loop: Option<BasicBlock<'ctx>>,
    tail_params: Vec<TailSlot<'ctx>>,
    /// Closure capture analysis by AST address (Phase 12 M1, from `borrow.rs`).
    closure_infos: HashMap<usize, crate::borrow::ClosureInfo>,
    pending_closures: Vec<closure::PendingClosure<'ctx>>,
    fn_thunks: HashMap<String, FunctionValue<'ctx>>,
    task_thunks: HashMap<String, FunctionValue<'ctx>>,
    closure_counter: usize,
    closure_owner: String,
    /// Locals of a closure body that are pointers to a borrowed outer variable.
    ref_captured: std::collections::HashSet<usize>,
    /// State of the generator function being generated (Phase 12 M2).
    gen_ctx: Option<generator::GenCtx<'ctx>>,
    /// the result type `T` of the `async fn` being generated (its frame's promise), if any
    async_item: Option<Ty>,
}

fn is_signed(t: &Ty) -> bool {
    matches!(t, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize)
}
fn is_int(t: &Ty) -> bool {
    matches!(t, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::I128 | Ty::Isize | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 | Ty::U128 | Ty::Usize)
}
fn is_float(t: &Ty) -> bool {
    matches!(t, Ty::F32 | Ty::F64)
}
fn is_unit_like(t: &Ty) -> bool {
    matches!(t, Ty::Unit | Ty::Never)
}

fn parse_int_text(text: &str, radix_prefix: Option<(&str, u32)>) -> Option<u128> {
    let t: String = text.chars().filter(|c| *c != '_').collect();
    match radix_prefix {
        Some((prefix, radix)) => {
            let body = t.strip_prefix(prefix).or_else(|| t.strip_prefix(&prefix.to_uppercase()))?;
            u128::from_str_radix(body, radix).ok()
        }
        None => t.parse::<u128>().ok(),
    }
}

fn unescape_char(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<u32> {
    let c = chars.next()?;
    if c != '\\' {
        return Some(c as u32);
    }
    match chars.next()? {
        'n' => Some('\n' as u32),
        't' => Some('\t' as u32),
        'r' => Some('\r' as u32),
        '0' => Some(0),
        '\\' => Some('\\' as u32),
        '\'' => Some('\'' as u32),
        '"' => Some('"' as u32),
        'x' => {
            let h: String = chars.by_ref().take(2).collect();
            u32::from_str_radix(&h, 16).ok()
        }
        'u' => {
            if chars.next()? != '{' {
                return None;
            }
            let mut h = String::new();
            loop {
                let c = chars.next()?;
                if c == '}' {
                    break;
                }
                h.push(c);
            }
            u32::from_str_radix(&h, 16).ok()
        }
        _ => None,
    }
}

fn unescape_str(body: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut it = body.chars().peekable();
    while it.peek().is_some() {
        let cp = unescape_char(&mut it)?;
        let ch = char::from_u32(cp)?;
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    Some(out)
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    pub fn new(context: &'ctx Context, name: &str, td: TargetData, types: &'a HashMap<usize, Ty>, choices: &'a HashMap<usize, String>, opts: Options) -> Self {
        let module = context.create_module(name);
        module.set_data_layout(&td.get_data_layout());
        Codegen {
            context,
            module,
            builder: context.create_builder(),
            alloca_builder: context.create_builder(),
            rt_builder: context.create_builder(),
            td,
            types,
            opts,
            structs: HashMap::new(),
            struct_layout: HashMap::new(),
            packed_ptrs: std::collections::HashSet::new(),
            enums: HashMap::new(),
            fns: HashMap::new(),
            methods: HashMap::new(),
            consts: HashMap::new(),
            trait_impls: HashMap::new(),
            choices,
            statics: HashMap::new(),
            const_depth: 0,
            cur_self: None,
            enum_layouts: HashMap::new(),
            strings: HashMap::new(),
            cur_fn: None,
            alloca_bb: None,
            ret_ty: Ty::Unit,
            locals: Vec::new(),
            loops: Vec::new(),
            by_ref_matches: std::collections::HashSet::new(),
            cur_match_by_ref: false,
            dyn_coercions: HashMap::new(),
            trait_defs: HashMap::new(),
            trait_generics: HashMap::new(),
            trait_impl_keys: HashMap::new(),
            vtables: HashMap::new(),
            drop_frames: Vec::new(),
            drop_glues: HashMap::new(),
            dead: false,
            block_counter: 0,
            cur_key: String::new(),
            cur_sret: None,
            export_fns: Vec::new(),
            export_sigs: Vec::new(),
            type_vis: HashMap::new(),
            import_fns: Vec::new(),
            import_sigs: Vec::new(),
            cb_sigs: Vec::new(),
            async_fns: Default::default(),
            fresh_slots: Default::default(),
            tail_calls: std::collections::HashSet::new(),
            tail_loop: None,
            tail_params: Vec::new(),
            closure_infos: HashMap::new(),
            pending_closures: Vec::new(),
            fn_thunks: HashMap::new(),
            task_thunks: HashMap::new(),
            closure_counter: 0,
            closure_owner: String::new(),
            ref_captured: std::collections::HashSet::new(),
            gen_ctx: None,
            async_item: None,
        }
    }

    // ------------------------------------------------------------------
    // Types
    // ------------------------------------------------------------------

    fn ptr_bits(&self) -> u32 {
        self.td.get_pointer_byte_size(None) * 8
    }

    fn int_ty(&self, bits: u32) -> IntType<'ctx> {
        self.context.custom_width_int_type(std::num::NonZeroU32::new(bits).unwrap()).unwrap()
    }

    fn unit_ty(&self) -> StructType<'ctx> {
        self.context.struct_type(&[], false)
    }

    fn unit(&self) -> V<'ctx> {
        self.unit_ty().const_zero().into()
    }

    fn str_ty(&self) -> StructType<'ctx> {
        let p = self.context.ptr_type(AddressSpace::default());
        self.context.struct_type(&[p.into(), self.int_ty(self.ptr_bits()).into()], false)
    }

    /// The `{ ptr, len, cap }` handle of a growable `[T]` or a `String` (Document 13 §1 point 3):
    /// the 24-byte stack value; the data lives on the heap behind the one allocation interface.
    fn handle_ty(&self) -> StructType<'ctx> {
        let p = self.context.ptr_type(AddressSpace::default());
        let u = self.int_ty(self.ptr_bits());
        self.context.struct_type(&[p.into(), u.into(), u.into()], false)
    }

    fn variants_of(&self, ty: &Ty) -> Option<Vec<(String, Vec<Ty>)>> {
        if let Some(v) = builtin_variants(ty) {
            return Some(v.into_iter().map(|(n, t)| (n.to_string(), t)).collect());
        }
        if let Ty::Named(n) = ty {
            return self.enums.get(n).cloned();
        }
        None
    }

    /// The user `drop` method (function key) when the struct/enum `n` implements `Drop` (Document 6 §9.9).
    pub(super) fn drop_impl_key(&self, n: &str) -> Option<String> {
        self.trait_impl_keys.get(&(n.to_string(), "Drop".to_string(), "drop".to_string())).cloned()
    }

    /// Index of the hidden "live" byte of a type that implements `Drop`: the LAST field of a struct,
    /// field 2 of an enum. A value is built with live = 1; a moved-out slot is all-zero, so live = 0
    /// and its glue does nothing. (Without it a `Drop` value whose fields are all zero could not be
    /// told apart from a moved-out slot.) `None` for every other type.
    pub(super) fn drop_flag_index(&self, ty: &Ty) -> Option<u32> {
        let Ty::Named(n) = ty else { return None };
        self.drop_impl_key(n)?;
        if let Some((fields, _)) = self.structs.get(n) {
            Some(fields.len() as u32)
        } else if self.enums.contains_key(n) {
            Some(2)
        } else {
            None
        }
    }

    fn llty(&mut self, ty: &Ty) -> R<BasicTypeEnum<'ctx>> {
        Ok(match ty {
            Ty::I8 | Ty::U8 => self.int_ty(8).into(),
            Ty::I16 | Ty::U16 => self.int_ty(16).into(),
            Ty::I32 | Ty::U32 => self.int_ty(32).into(),
            Ty::I64 | Ty::U64 => self.int_ty(64).into(),
            Ty::I128 | Ty::U128 => self.int_ty(128).into(),
            Ty::Isize | Ty::Usize => self.int_ty(self.ptr_bits()).into(),
            Ty::F32 => self.context.f32_type().into(),
            Ty::F64 => self.context.f64_type().into(),
            Ty::Bool => self.int_ty(1).into(),
            Ty::RawPtr(..) => self.context.ptr_type(AddressSpace::default()).into(),
            Ty::Char => self.int_ty(32).into(),
            Ty::Unit | Ty::Never => self.unit_ty().into(),
            Ty::StringTy => self.handle_ty().into(),
            Ty::Tuple(ts) => {
                let mut fs = Vec::new();
                for t in ts {
                    fs.push(self.llty(t)?);
                }
                self.context.struct_type(&fs, false).into()
            }
            // `Spinlock` is one word; its guard (like every guard) is one pointer to the lock (Phase 13 M2)
            Ty::Named(n) if n == "Spinlock" && !self.structs.contains_key(n) => self.int_ty(32).into(),
            Ty::Named(n) if n == "SpinlockGuard" && !self.structs.contains_key(n) => self.context.ptr_type(AddressSpace::default()).into(),
            Ty::Named(n) => {
                if let Some((fields, _)) = self.structs.get(n).cloned() {
                    let mut fs = Vec::new();
                    for (_, t) in &fields {
                        fs.push(self.llty(t)?);
                    }
                    if self.drop_impl_key(n).is_some() {
                        fs.push(self.context.i8_type().into()); // the hidden "live" byte (see `drop_flag_index`)
                    }
                    match self.struct_layout.get(n).copied() {
                        // `@pack`: no padding, alignment 1
                        Some((true, _)) => self.context.struct_type(&fs, true).into(),
                        // `@align(N)`: a trailing zero-length array of an N-aligned vector type raises the
                        // struct's alignment (and so its size) to N without moving any field
                        Some((false, a)) if a > 1 => {
                            let vt = self.context.i8_type().vec_type(a as u32);
                            fs.push(vt.array_type(0).into());
                            self.context.struct_type(&fs, false).into()
                        }
                        _ => self.context.struct_type(&fs, false).into(),
                    }
                } else if self.enums.contains_key(n) {
                    self.enum_layout(ty)?.llty.into()
                } else {
                    return Err(CgErr(format!("unknown type `{}`", n)));
                }
            }
            Ty::OptionTy(_) | Ty::ResultTy(..) => self.enum_layout(ty)?.llty.into(),
            Ty::Fixed(t, n) => {
                let et = self.llty(t)?;
                let n = u32::try_from(*n).map_err(|_| CgErr(format!("array length {} is too large", n)))?;
                et.array_type(n).into()
            }
            Ty::Ref(_, inner) => match inner.as_ref() {
                // `&[T]`: a slice view, `{ data pointer, length }` (Document 13 §1 point 3 style fat pointer).
                Ty::Array(_) => self.str_ty().into(),
                // `&str` has the same `{ptr, len}` shape as a string value.
                Ty::Str => self.str_ty().into(),
                // `&dyn Trait`: a fat pointer `{ data, vtable }`
                Ty::DynTrait(..) => self.fat_ty().into(),
                _ => self.context.ptr_type(AddressSpace::default()).into(),
            },
            Ty::Str => return unsupported("the unsized `str` type (use `&str`)", 16),
            Ty::Array(elem) => {
                self.llty(elem)?; // the element type must be representable
                self.handle_ty().into()
            }
            // a function value: `{ code, env }` (Document 10 §9.5)
            Ty::Fn(..) => self.fat_ty().into(),
            // `Box<T, A>` (Document 13 §3.2): `{ data, allocator }`; `Box<dyn Trait, A>`: `{ data, vtable, allocator }`.
            // The data pointer is always the FIRST field, so code that only needs the pointer can load field 0.
            Ty::Generic(n, a) if n == "Box" && a.len() == 2 => {
                let p = self.context.ptr_type(AddressSpace::default());
                if matches!(a.first(), Some(crate::types::GenericArg::Type(Ty::DynTrait(..)))) {
                    self.context.struct_type(&[p.into(), p.into(), p.into()], false).into()
                } else {
                    self.context.struct_type(&[p.into(), p.into()], false).into()
                }
            }
            Ty::Generic(n, a) if n == "Box" && matches!(a.first(), Some(crate::types::GenericArg::Type(Ty::DynTrait(..)))) => self.fat_ty().into(),
            // `Atomic<T>` is stored as the plain integer (`bool` as a byte, `*mut T` as a pointer)
            Ty::Generic(n, a) if n == "Atomic" && matches!(a.first(), Some(crate::types::GenericArg::Type(_))) => {
                let Some(crate::types::GenericArg::Type(t)) = a.first() else { unreachable!() };
                match t {
                    Ty::Bool => self.context.i8_type().into(),
                    Ty::RawPtr(..) => self.context.ptr_type(AddressSpace::default()).into(),
                    other => self.llty(other)?,
                }
            }
            // `Mutex<T>` / `RwLock<T>`: `{ [8 x i32] lock words, T }`; their guards: a pointer to the lock (Phase 13 M2)
            Ty::Generic(n, a) if crate::locks::is_lock_generic(n) && matches!(a.first(), Some(crate::types::GenericArg::Type(_))) => {
                let Some(crate::types::GenericArg::Type(t)) = a.first() else { unreachable!() };
                let t = t.clone();
                self.lock_obj_ty(&t)?.into()
            }
            Ty::Generic(n, _) if crate::locks::is_guard_generic(n) => self.context.ptr_type(AddressSpace::default()).into(),
            // `Sender<T>` / `Receiver<T>`: one pointer to the runtime channel object (Phase 13 M3)
            Ty::Generic(n, _) if crate::channels::is_chan_generic(n) => self.context.ptr_type(AddressSpace::default()).into(),
            // `Rc<dyn T>` / `Arc<dyn T>` / `Weak<dyn T>`: a fat handle `{ object pointer, vtable }` (Phase 13 M0)
            Ty::Generic(n, a) if matches!(n.as_str(), "Rc" | "Arc" | "Weak") && matches!(a.first(), Some(crate::types::GenericArg::Type(Ty::DynTrait(..)))) => self.fat_ty().into(),
            Ty::Generic(n, _) if crate::types::is_heap_generic(n) => self.context.ptr_type(AddressSpace::default()).into(),
            Ty::Generic(..) | Ty::TypeParam(_) | Ty::Assoc(..) | Ty::Infer(_) | Ty::SymFixed(..) | Ty::ConstVal(_) => {
                return Err(CgErr(format!("internal error: the type `{}` reached code generation without being monomorphized", ty)))
            }
            Ty::DynTrait(..) => return Err(CgErr("`dyn Trait` is unsized: use `Box<dyn Trait>` or `borrow dyn Trait` (Document 13 §1 point 4)".into())),
            Ty::Null => return Err(CgErr("`null` has no type here: it is only valid where a raw pointer type is expected (Document 23 §17.9)".into())),
        })
    }

    fn enum_layout(&mut self, ty: &Ty) -> R<EnumLayoutRef<'ctx>> {
        let key = ty.to_string();
        if !self.enum_layouts.contains_key(&key) {
            let variants = self.variants_of(ty).ok_or_else(|| CgErr(format!("`{}` is not an enum", ty)))?;
            let mut vsts = Vec::new();
            let mut max_size = 0u64;
            let mut max_align = 8u64;
            for (_, fields) in &variants {
                let mut fs = Vec::new();
                for f in fields {
                    fs.push(self.llty(f)?);
                }
                let st = self.context.struct_type(&fs, false);
                max_align = max_align.max(self.td.get_abi_alignment(&st) as u64);
                max_size = max_size.max(self.td.get_abi_size(&st));
                vsts.push(st);
            }
            // The payload is an array of integers as wide as the strictest variant alignment (8 bytes,
            // or 16 for a payload holding an `i128`), so every variant struct sits correctly aligned in it.
            let unit = max_align.max(8);
            let words = max_size.div_ceil(unit) as u32;
            let payload = self.int_ty((unit * 8) as u32).array_type(words);
            let llty = if matches!(ty, Ty::Named(n) if self.drop_impl_key(n).is_some()) {
                // a `Drop` enum carries the hidden "live" byte as field 2 (see `drop_flag_index`)
                self.context.struct_type(&[self.int_ty(32).into(), payload.into(), self.context.i8_type().into()], false)
            } else {
                self.context.struct_type(&[self.int_ty(32).into(), payload.into()], false)
            };
            self.enum_layouts.insert(key.clone(), EnumLayout { llty, variants: vsts });
        }
        let l = &self.enum_layouts[&key];
        Ok(EnumLayoutRef { llty: l.llty, variants: l.variants.clone() })
    }

    fn ty_of(&self, e: &Expr) -> R<Ty> {
        self.types
            .get(&(e as *const Expr as usize))
            .cloned()
            .ok_or_else(|| CgErr("internal: the type checker recorded no type for an expression".into()))
    }

    // ------------------------------------------------------------------
    // Block / builder helpers
    // ------------------------------------------------------------------

    fn new_block(&mut self, name: &str) -> BasicBlock<'ctx> {
        self.block_counter += 1;
        self.context.append_basic_block(self.cur_fn.unwrap(), name)
    }

    fn position(&mut self, bb: BasicBlock<'ctx>) {
        self.builder.position_at_end(bb);
        self.dead = false;
    }

    /// After a terminator: continue emitting into a fresh unreachable block.
    fn terminate(&mut self) {
        let bb = self.new_block("dead");
        self.builder.position_at_end(bb);
        self.dead = true;
    }

    fn alloca(&mut self, ty: BasicTypeEnum<'ctx>, name: &str) -> R<PointerValue<'ctx>> {
        let bb = self.alloca_bb.unwrap();
        // A helper function (a thunk, a drop glue…) is generated in the middle of another one: its slots must live in
        // ITS entry block, not in the outer function's. Helpers have no loops, so a plain alloca at the insertion
        // point is fine there.
        if let Some(cur) = self.builder.get_insert_block() {
            if cur.get_parent() != bb.get_parent() {
                return Ok(self.builder.build_alloca(ty, name)?);
            }
        }
        self.alloca_builder.position_at_end(bb);
        Ok(self.alloca_builder.build_alloca(ty, name)?)
    }

    /// Stores zero into a slot made by `alloca`, right after the slot itself (in whichever function it lives).
    fn zero_slot(&mut self, p: PointerValue<'ctx>, lt: BasicTypeEnum<'ctx>) -> R<()> {
        let Some(inst) = p.as_instruction() else { return Err(CgErr("internal: a slot is not an instruction".into())) };
        match inst.get_next_instruction() {
            Some(next) => self.alloca_builder.position_before(&next),
            None => self.alloca_builder.position_at_end(inst.get_parent().unwrap()),
        }
        self.alloca_builder.build_store(p, lt.const_zero())?;
        Ok(())
    }

    fn alloca_ty(&mut self, ty: &Ty, name: &str) -> R<PointerValue<'ctx>> {
        let lt = self.llty(ty)?;
        self.alloca(lt, name)
    }

    fn lookup_local(&self, name: &str) -> Option<(PointerValue<'ctx>, Ty)> {
        for s in self.locals.iter().rev() {
            if let Some(x) = s.get(name) {
                return Some(x.clone());
            }
        }
        None
    }

    fn declare_local(&mut self, name: &str, ty: &Ty) -> R<PointerValue<'ctx>> {
        let p = self.alloca_owning(ty, name)?;
        self.locals.last_mut().unwrap().insert(name.to_string(), (p, ty.clone()));
        self.register_local_drop(p, ty);
        Ok(p)
    }

    /// A parameter whose caller made a private copy (a big aggregate passed by pointer): the callee uses that
    /// copy as its local, without copying it again.
    fn declare_local_at(&mut self, name: &str, ty: &Ty, p: PointerValue<'ctx>) {
        self.locals.last_mut().unwrap().insert(name.to_string(), (p, ty.clone()));
        self.register_local_drop(p, ty);
    }

    fn zero_of(&mut self, ty: &Ty) -> R<V<'ctx>> {
        Ok(self.llty(ty)?.const_zero())
    }

    // ------------------------------------------------------------------
    // Runtime support (declared lazily)
    // ------------------------------------------------------------------

    fn global_str(&mut self, bytes: &[u8]) -> PointerValue<'ctx> {
        if let Some(p) = self.strings.get(bytes) {
            return *p;
        }
        let arr = self.context.const_string(bytes, false);
        let g = self.module.add_global(arr.get_type(), None, &format!(".str.{}", self.strings.len()));
        g.set_initializer(&arr);
        g.set_constant(true);
        g.set_unnamed_addr(true);
        g.set_linkage(inkwell::module::Linkage::Private);
        let p = g.as_pointer_value();
        self.strings.insert(bytes.to_vec(), p);
        p
    }

    fn c_str(&mut self, s: &str) -> PointerValue<'ctx> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        self.global_str(&b)
    }

    fn get_extern(&mut self, name: &str, ret: Option<BasicTypeEnum<'ctx>>, params: &[BasicMetadataTypeEnum<'ctx>], varargs: bool) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            return f;
        }
        let ft = match ret {
            Some(r) => r.fn_type(params, varargs),
            None => self.context.void_type().fn_type(params, varargs),
        };
        self.module.add_function(name, ft, None)
    }

    fn noreturn(&self, f: FunctionValue<'ctx>) {
        let kind = Attribute::get_named_enum_kind_id("noreturn");
        f.add_attribute(AttributeLoc::Function, self.context.create_enum_attribute(kind, 0));
    }

    /// `__mtn_panic(ptr, len)`: Document 11 §4's panic. Writes
    /// `thread 'main' panicked: <msg>` to stderr and exits with code 101.
    fn panic_fn(&mut self) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function("__mtn_panic") {
            return f;
        }
        let ptr = self.context.ptr_type(AddressSpace::default());
        let iptr = self.int_ty(self.ptr_bits());
        let i32t = self.context.i32_type();
        let write = self.get_extern("write", Some(iptr.into()), &[i32t.into(), ptr.into(), iptr.into()], false);
        let exit = self.get_extern("exit", None, &[i32t.into()], false);
        self.noreturn(exit);
        let ft = self.context.void_type().fn_type(&[ptr.into(), iptr.into()], false);
        let f = self.module.add_function("__mtn_panic", ft, None);
        self.noreturn(f);
        let bb = self.context.append_basic_block(f, "entry");
        let b = &self.rt_builder;
        b.position_at_end(bb);
        let prefix = b"thread 'main' panicked: ";
        let pre_arr = self.context.const_string(prefix, false);
        let pg = self.module.add_global(pre_arr.get_type(), None, ".str.panic_prefix");
        pg.set_initializer(&pre_arr);
        pg.set_constant(true);
        pg.set_linkage(inkwell::module::Linkage::Private);
        let nl_arr = self.context.const_string(b"\n", false);
        let ng = self.module.add_global(nl_arr.get_type(), None, ".str.panic_nl");
        ng.set_initializer(&nl_arr);
        ng.set_constant(true);
        ng.set_linkage(inkwell::module::Linkage::Private);
        let two = i32t.const_int(2, false);
        let _ = b.build_call(write, &[two.into(), pg.as_pointer_value().into(), iptr.const_int(prefix.len() as u64, false).into()], "");
        let _ = b.build_call(write, &[two.into(), f.get_nth_param(0).unwrap().into(), f.get_nth_param(1).unwrap().into()], "");
        let _ = b.build_call(write, &[two.into(), ng.as_pointer_value().into(), iptr.const_int(1, false).into()], "");
        let _ = b.build_call(exit, &[i32t.const_int(101, false).into()], "");
        let _ = b.build_unreachable();
        f
    }

    /// The ONE internal allocation interface (Phase 11b M6): `__mtn_alloc(size, align) -> ptr`
    /// and `__mtn_dealloc(ptr, size, align)`. Today they sit on the system `malloc`/`aligned_alloc`/`free`;
    /// swapping the allocator later means changing only these two functions.
    pub(super) fn is_wasm(&self) -> bool {
        self.module.get_triple().as_str().to_string_lossy().starts_with("wasm32")
    }

    fn alloc_fns(&mut self) -> (FunctionValue<'ctx>, FunctionValue<'ctx>) {
        if let (Some(a), Some(d)) = (self.module.get_function("__mtn_alloc"), self.module.get_function("__mtn_dealloc")) {
            return (a, d);
        }
        let ptr = self.context.ptr_type(AddressSpace::default());
        let iptr = self.int_ty(self.ptr_bits());
        if self.is_wasm() {
            // the wasm runtime (`runtime/mtn_rt_wasm.c`) defines the two functions: its own size-class allocator
            // (Document 21 §9.8); the generated code calls them exactly as on native
            let fa = self.module.add_function("__mtn_alloc", ptr.fn_type(&[iptr.into(), iptr.into()], false), None);
            let fd = self.module.add_function("__mtn_dealloc", self.context.void_type().fn_type(&[ptr.into(), iptr.into(), iptr.into()], false), None);
            return (fa, fd);
        }
        let malloc = self.get_extern("malloc", Some(ptr.into()), &[iptr.into()], false);
        let aligned = self.get_extern("aligned_alloc", Some(ptr.into()), &[iptr.into(), iptr.into()], false);
        let free = self.get_extern("free", None, &[ptr.into()], false);
        // __mtn_alloc
        let fa = self.module.add_function("__mtn_alloc", ptr.fn_type(&[iptr.into(), iptr.into()], false), None);
        let (entry, small, big) = (self.context.append_basic_block(fa, "entry"), self.context.append_basic_block(fa, "small"), self.context.append_basic_block(fa, "big"));
        let b = &self.rt_builder;
        b.position_at_end(entry);
        let size = fa.get_nth_param(0).unwrap().into_int_value();
        let align = fa.get_nth_param(1).unwrap().into_int_value();
        let c = b.build_int_compare(IntPredicate::ULE, align, iptr.const_int(16, false), "").unwrap();
        let _ = b.build_conditional_branch(c, small, big);
        b.position_at_end(small);
        let r = b.build_call(malloc, &[size.into()], "").unwrap();
        let ValueKind::Basic(rv) = r.try_as_basic_value() else { unreachable!() };
        let _ = b.build_return(Some(&rv));
        b.position_at_end(big);
        // aligned_alloc wants size to be a multiple of the alignment: round up.
        let am1 = b.build_int_sub(align, iptr.const_int(1, false), "").unwrap();
        let rounded = b.build_and(b.build_int_add(size, am1, "").unwrap(), b.build_not(am1, "").unwrap(), "").unwrap();
        let r2 = b.build_call(aligned, &[align.into(), rounded.into()], "").unwrap();
        let ValueKind::Basic(rv2) = r2.try_as_basic_value() else { unreachable!() };
        let _ = b.build_return(Some(&rv2));
        // __mtn_dealloc
        let fd = self.module.add_function("__mtn_dealloc", self.context.void_type().fn_type(&[ptr.into(), iptr.into(), iptr.into()], false), None);
        let e2 = self.context.append_basic_block(fd, "entry");
        let b = &self.rt_builder;
        b.position_at_end(e2);
        let _ = b.build_call(free, &[fd.get_nth_param(0).unwrap().into()], "");
        let _ = b.build_return(None);
        (fa, fd)
    }

    /// Emits a call to the panic routine with a constant message, followed by
    /// `unreachable`. Leaves the builder in the (now terminated) block.
    fn emit_panic(&mut self, msg: &str) -> R<()> {
        let f = self.panic_fn();
        let p = self.global_str(msg.as_bytes());
        let len = self.int_ty(self.ptr_bits()).const_int(msg.len() as u64, false);
        self.builder.build_call(f, &[p.into(), len.into()], "")?;
        self.builder.build_unreachable()?;
        Ok(())
    }

    /// `if cond { panic(msg) }`, continuing in the non-panicking block.
    fn panic_if(&mut self, cond: IntValue<'ctx>, msg: &str) -> R<()> {
        let fail = self.new_block("panic");
        let ok = self.new_block("ok");
        self.builder.build_conditional_branch(cond, fail, ok)?;
        self.builder.position_at_end(fail);
        self.emit_panic(msg)?;
        self.position(ok);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Items
    // ------------------------------------------------------------------

    /// `Self` -> the current impl type, inside a resolved type.
    fn subst_self(&self, t: Ty) -> Ty {
        let Some(selfty) = &self.cur_self else { return t };
        fn go(t: Ty, s: &Ty) -> Ty {
            match t {
                Ty::Named(n) if n == "Self" => s.clone(),
                Ty::Assoc(b, n) => {
                    let nb = go(*b, s);
                    crate::types::lookup_assoc(&nb, &n).unwrap_or(Ty::Assoc(Box::new(nb), n))
                }
                Ty::Array(i) => Ty::Array(Box::new(go(*i, s))),
                Ty::Fixed(i, n) => Ty::Fixed(Box::new(go(*i, s)), n),
                Ty::Tuple(ts) => Ty::Tuple(ts.into_iter().map(|x| go(x, s)).collect()),
                Ty::Ref(m, i) => Ty::Ref(m, Box::new(go(*i, s))),
                Ty::OptionTy(i) => Ty::OptionTy(Box::new(go(*i, s))),
                Ty::ResultTy(o, e) => Ty::ResultTy(Box::new(go(*o, s)), Box::new(go(*e, s))),
                other => other,
            }
        }
        go(t, selfty)
    }

    /// A written type, with aliases expanded and `Self` resolved.
    pub(crate) fn rty(&self, t: &Type) -> Ty {
        self.subst_self(resolve_type(t))
    }

    /// The expressions the type checker coerced to a trait object.
    pub fn set_dyn_coercions(&mut self, m: HashMap<usize, (Ty, Ty)>) {
        self.dyn_coercions = m;
    }

    /// The `match` expressions the type checker matched through a reference.
    pub fn set_by_ref_matches(&mut self, s: std::collections::HashSet<usize>) {
        self.by_ref_matches = s;
    }

    /// The capture analysis of every closure literal (from `borrow.rs`, on the final program).
    pub fn set_closure_infos(&mut self, m: HashMap<usize, crate::borrow::ClosureInfo>) {
        self.closure_infos = m;
    }

    pub fn generate(&mut self, program: &'a Program) -> Result<(), Vec<String>> {
        let mut errors: Vec<String> = Vec::new();
        let items = crate::desugar::all_items(program);
        crate::types::register_item_context(&items);
        let mut work: Vec<FnWork<'a>> = Vec::new();
        let mut statics: Vec<&'a StaticDecl> = Vec::new();
        self.register_items(&items, &mut work, &mut statics, &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
        for st in &statics {
            if let Err(e) = self.declare_static(st) {
                errors.push(format!("in static `{}`: {}", st.name, e.0));
            }
        }
        // Pass 1: declare every function so bodies can call in any order.
        for w in &work {
            if let Err(e) = self.declare_fn(w) {
                errors.push(format!("in `{}`: {}", w.key, e.0));
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        for w in &work {
            if w.decl.is_async {
                self.async_fns.insert(w.key.clone());
            }
            if let Some(n) = &w.export {
                self.export_fns.push((w.key.clone(), n.clone()));
            }
            if let Some(j) = &w.decl.js_import {
                let ns = match &j.namespace {
                    None => "js".to_string(),
                    Some(n) => format!("js:{}", n),
                };
                self.import_fns.push((w.key.clone(), ns, crate::resolve::plain_name(&w.key)));
            }
        }
        if self.is_wasm() {
            self.collect_exports()?;
            self.collect_imports()?;
        } else {
            self.export_fns.clear();
            self.import_fns.clear();
        }
        // Pass 2: bodies.
        for w in &work {
            if let Err(e) = self.gen_fn(w) {
                errors.push(format!("in `{}`: {}", w.key, e.0));
            }
        }
        // closure bodies (a body may create further closures)
        while let Some(pc) = self.pending_closures.pop() {
            let owner = pc.owner.clone();
            if let Err(e) = self.gen_closure_body(pc) {
                errors.push(format!("in a closure inside `{}`: {}", owner, e.0));
            }
        }
        if errors.is_empty() && self.is_wasm() {
            if let Err(e) = self.gen_exports() {
                errors.push(e.0);
            } else if let Err(e) = self.gen_callbacks() {
                errors.push(e.0);
            }
        }
        if errors.is_empty() {
            if let Err(e) = self.gen_main_wrapper() {
                errors.push(e.0);
            }
        }
        if errors.is_empty() {
            // big aggregates never stay SSA values (bigagg.rs)
            if let Err(e) = self.lower_big_aggregates() {
                errors.push(e.0);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn register_items(&mut self, items: &[&'a Item], work: &mut Vec<FnWork<'a>>, statics: &mut Vec<&'a StaticDecl>, errors: &mut Vec<String>) {
        for item in items {
            let item: &'a Item = item;
            match &item.kind {
                ItemKind::Fn(f) => {
                    if work.iter().any(|w| w.key == f.name) {
                        errors.push(format!("function `{}` is defined more than once (items nested in functions share one namespace)", f.name));
                        continue;
                    }
                    let root = match &item.module {
                        Some(p) => !p.first().map_or(false, |s| s.starts_with('@')),
                        None => true,
                    };
                    let export = if f.is_export && root { Some(crate::resolve::plain_name(&f.name)) } else { None };
                    work.push(FnWork { key: f.name.clone(), decl: f, self_ty: None, export });
                }
                ItemKind::Struct(s) => {
                    if !s.generics.0.is_empty() {
                        errors.push(format!("internal error: generic struct `{}` reached code generation without being monomorphized", s.name));
                        continue;
                    }
                    if self.structs.contains_key(&s.name) || self.enums.contains_key(&s.name) {
                        errors.push(format!("type `{}` is defined more than once", s.name));
                        continue;
                    }
                    let (fields, is_tuple) = match &s.body {
                        StructBody::Named(fs) => (fs.iter().map(|f| (f.name.clone(), resolve_type(&f.ty))).collect(), false),
                        StructBody::Tuple(ts) => (ts.iter().enumerate().map(|(i, t)| (i.to_string(), resolve_type(t))).collect(), true),
                        StructBody::Unit => (Vec::new(), false),
                    };
                    let packed = item.attrs.iter().any(|a| a.name == "pack");
                    let align = item.attrs.iter().find(|a| a.name == "align").and_then(|a| match a.args.first() {
                        Some(Expr::Literal(Literal::Int(t))) => t.replace('_', "").parse::<u64>().ok(),
                        _ => None,
                    });
                    if packed || align.is_some() {
                        self.struct_layout.insert(s.name.clone(), (packed, align.unwrap_or(0)));
                    }
                    if item.module.is_some() {
                        let fv: Vec<Visibility> = match &s.body {
                            StructBody::Named(fs) => fs.iter().map(|f| f.visibility).collect(),
                            StructBody::Tuple(ts) => (0..ts.len()).map(|i| s.tuple_vis.get(i).copied().unwrap_or(Visibility::Private)).collect(),
                            StructBody::Unit => Vec::new(),
                        };
                        self.type_vis.insert(s.name.clone(), (item.visibility, fv));
                    }
                    self.structs.insert(s.name.clone(), (fields, is_tuple));
                }
                ItemKind::Enum(en) => {
                    if !en.generics.0.is_empty() {
                        errors.push(format!("internal error: generic enum `{}` reached code generation without being monomorphized", en.name));
                        continue;
                    }
                    if self.structs.contains_key(&en.name) || self.enums.contains_key(&en.name) {
                        errors.push(format!("type `{}` is defined more than once", en.name));
                        continue;
                    }
                    let vs = en.variants.iter().map(|v| (v.name.clone(), v.data.iter().map(resolve_type).collect())).collect();
                    if item.module.is_some() {
                        self.type_vis.insert(en.name.clone(), (item.visibility, Vec::new()));
                    }
                    self.enums.insert(en.name.clone(), vs);
                }
                ItemKind::TargetBlock(kind, inner) => {
                    // Document 2 §8: a native build includes `native` and `all` blocks only.
                    if matches!(kind, TargetKind::Native | TargetKind::All) {
                        let refs: Vec<&'a Item> = inner.iter().collect();
                        self.register_items(&refs, work, statics, errors);
                    }
                }
                ItemKind::Impl(im) => {
                    if !im.generics.0.is_empty() {
                        errors.push("internal error: a generic `impl` block reached code generation without being monomorphized".into());
                        continue;
                    }
                    if !im.target.args.is_empty() {
                        errors.push("internal error: an `impl` of a generic type reached code generation without being monomorphized".into());
                        continue;
                    }
                    // An impl of a generic trait is told apart by its trait arguments
                    // (`Convert<f64>` vs `Convert<bool>`), so each gets its own function keys.
                    let trait_args: Vec<Ty> = im.trait_ref.as_ref().map(|t| t.args.iter().map(resolve_type).collect()).unwrap_or_default();
                    let target_ty = resolve_type(&Type::Primitive(im.target.name.clone()));
                    let tystr = target_ty.to_string();
                    let trait_name = im.trait_ref.as_ref().map(|t| t.name.clone());
                    for ii in &im.items {
                        let ImplItem::Fn(f) = ii else { continue };
                        // a generic method is only a template: `mono` made its `name$args` instances
                        if !f.generics.0.is_empty() {
                            continue;
                        }
                        let label = trait_name.as_ref().map(|t| crate::types::trait_label(t, &trait_args));
                        let key = match &label {
                            Some(l) => format!("{}::{}::{}", tystr, l, f.name),
                            None => format!("{}::{}", tystr, f.name),
                        };
                        if let Some(l) = &label {
                            if !trait_args.is_empty() && self.trait_impls.insert((tystr.clone(), l.clone(), f.name.clone()), key.clone()).is_some() {
                                errors.push(format!("`impl {} for {}` is defined more than once", l, tystr));
                            }
                        }
                        if work.iter().any(|w| w.key == key) {
                            errors.push(format!("method `{}` is defined more than once", key));
                            continue;
                        }
                        if let Some(tn) = &trait_name {
                            self.trait_impl_keys.insert((tystr.clone(), tn.clone(), f.name.clone()), key.clone());
                        }
                        let entry = self.methods.entry((tystr.clone(), f.name.clone())).or_default();
                        if trait_name.is_none() {
                            entry.insert(0, key.clone());
                        } else {
                            entry.push(key.clone());
                        }
                        work.push(FnWork { key, decl: f, self_ty: Some(target_ty.clone()), export: None });
                    }
                }
                ItemKind::Trait(t) => {
                    // Default method bodies are copied into every implementing `impl`
                    // before type checking (`desugar::inline_default_methods`), so a
                    // trait item itself generates no code; its method list (in declaration
                    // order) is the layout of the vtables of `dyn Trait` (Phase 11c C5).
                    let mut ms = Vec::new();
                    for ti in &t.items {
                        let TraitItem::Fn(f) = ti else { continue };
                        let self_kind = f.params.first().filter(|p| p.name == "self").map(|p| match p.ownership {
                            OwnershipMod::Borrow => PMode::Ref(false),
                            OwnershipMod::BorrowMut => PMode::Ref(true),
                            _ => PMode::Value,
                        });
                        let params: Vec<(String, Ty, PMode)> = f
                            .params
                            .iter()
                            .filter(|p| p.name != "self")
                            .map(|p| {
                                let mode = if p.is_variadic {
                                    PMode::Variadic
                                } else {
                                    match p.ownership {
                                        OwnershipMod::Borrow => PMode::Ref(false),
                                        OwnershipMod::BorrowMut => PMode::Ref(true),
                                        _ => PMode::Value,
                                    }
                                };
                                (p.name.clone(), resolve_type(&p.ty), mode)
                            })
                            .collect();
                        let ret = f.return_type.as_ref().map(resolve_type).unwrap_or(Ty::Unit);
                        ms.push(dynamic::TraitMethod { name: f.name.clone(), self_kind, params, ret, generic: !f.generics.0.is_empty() });
                    }
                    self.trait_defs.insert(t.name.clone(), ms);
                    self.trait_generics.insert(
                        t.name.clone(),
                        t.generics.0.iter().map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.clone() }).collect(),
                    );
                }
                ItemKind::Const(c) => {
                    let ty = resolve_type(&c.ty);
                    if self.consts.insert(c.name.clone(), (&c.value, ty)).is_some() {
                        errors.push(format!("constant `{}` is defined more than once", c.name));
                    }
                }
                ItemKind::Static(st) => statics.push(st),
                ItemKind::TypeAlias(a) => {
                    if !a.generics.0.is_empty() {
                        errors.push(format!("internal error: generic type alias `{}` reached code generation without being expanded", a.name));
                    }
                }
                // `mod` / `use` / `import` are removed by the name-resolution pass (Phase 14 M2)
                ItemKind::Mod(_) | ItemKind::Use(_) | ItemKind::Import(_) => errors.push("internal error: a `mod`/`use`/`import` item reached code generation".into()),
                ItemKind::Table(_) | ItemKind::Index(_) | ItemKind::Schema(_) => errors.push("`table`/`index`/`schema` are not yet supported by codegen — Phase 18".into()),
                ItemKind::Ui(_) | ItemKind::Component(_) => errors.push("`ui`/`component` are not yet supported by codegen — Phase 19".into()),
                ItemKind::Server(_) => errors.push("`server` is not yet supported by codegen — Phase 17".into()),
                // Unreachable: `desugar_actors` (Phase 12 M5) lowers every `actor` before codegen.
                ItemKind::Actor(_) => errors.push("internal error: an `actor` reached code generation (it should have been lowered earlier)".into()),
            }
        }
    }

    fn fn_symbol(key: &str) -> String {
        format!("mtn_{}", key)
    }

    /// A `static` (Document 3 Category A): one fixed global with a constant
    /// initializer. Statics are read-only in this phase (the AST has no
    /// `static mut`; interior mutability needs `Atomic<T>`, `Mutex<T>` or `RwLock<T>`).
    fn declare_static(&mut self, st: &StaticDecl) -> R<()> {
        let ty = resolve_type(&st.ty);
        let init = self.const_val(&st.value, &ty)?;
        let lt = self.llty(&ty)?;
        let g = self.module.add_global(lt, None, &format!("mtn_static_{}", st.name));
        g.set_initializer(&init);
        // an `Atomic<T>` (or a struct holding one) is written at run time: its global cannot be constant
        g.set_constant(!{ let t = format!("{}", ty); t.contains("Atomic<") || t.contains("Mutex<") || t.contains("RwLock<") || t.contains("Spinlock") });
        if self.statics.insert(st.name.clone(), (g.as_pointer_value(), ty)).is_some() {
            return Err(CgErr(format!("static `{}` is defined more than once", st.name)));
        }
        Ok(())
    }

    /// Constant folding for `static` initializers: literals, tuples, arrays,
    /// struct literals, other constants.
    fn const_val(&mut self, e: &Expr, ty: &Ty) -> R<V<'ctx>> {
        self.const_depth += 1;
        if self.const_depth > 64 {
            self.const_depth -= 1;
            return Err(CgErr("constants refer to each other in a cycle".into()));
        }
        let r = self.const_val_inner(e, ty);
        self.const_depth -= 1;
        r
    }

    fn const_val_inner(&mut self, e: &Expr, ty: &Ty) -> R<V<'ctx>> {
        // Constant arithmetic / comparisons of literals and consts are folded here.
        if is_int(ty) || is_float(ty) || matches!(ty, Ty::Bool | Ty::Char) {
            if let Some(cv) = self.fold(e)? {
                return self.cv_to_value(cv, ty);
            }
        }
        let bad = || CgErr("a `static` initializer must be a constant literal expression (literals, tuples, arrays, struct literals, other constants)".into());
        match e {
            Expr::Paren(i) => self.const_val(i, ty),
            // `static C: Atomic<u64> = Atomic::new(0);`
            Expr::Call { callee, args } if args.len() == 1 && matches!(callee.as_ref(), Expr::Path(p) if p.len() == 2 && p[0] == "Atomic" && p[1] == "new") => {
                let Ty::Generic(n, ga) = ty else { return Err(bad()) };
                let Some(crate::types::GenericArg::Type(inner)) = ga.first() else { return Err(bad()) };
                if n != "Atomic" {
                    return Err(bad());
                }
                let inner = inner.clone();
                let v = self.const_val(&args[0].value, &inner)?;
                if inner == Ty::Bool {
                    // stored as a byte
                    let iv = v.into_int_value();
                    return Ok(self.context.i8_type().const_int(iv.get_zero_extended_constant().unwrap_or(0), false).into());
                }
                Ok(v)
            }
            // `static M: Mutex<i32> = Mutex::new(0);`, `static L: Spinlock = Spinlock::new();`
            Expr::Call { callee, args } if matches!(callee.as_ref(), Expr::Path(p) if p.len() == 2 && p[1] == "new" && (crate::locks::is_lock_generic(&p[0]) || p[0] == "Spinlock")) => {
                match ty {
                    Ty::Named(n) if n == "Spinlock" && args.is_empty() => Ok(self.int_ty(32).const_zero().into()),
                    Ty::Generic(n, ga) if crate::locks::is_lock_generic(n) && args.len() == 1 => {
                        let Some(crate::types::GenericArg::Type(inner)) = ga.first() else { return Err(bad()) };
                        let inner = inner.clone();
                        let v = self.const_val(&args[0].value, &inner)?;
                        let state = self.int_ty(32).array_type(8).const_zero();
                        Ok(self.context.const_struct(&[state.into(), v], false).into())
                    }
                    _ => Err(bad()),
                }
            }
            Expr::Literal(l) => self.literal(l, ty, false),
            Expr::Unary { op: UnaryOp::Neg, expr } => match expr.as_ref() {
                Expr::Literal(l @ (Literal::Int(_) | Literal::IntHex(_) | Literal::IntOct(_) | Literal::IntBin(_) | Literal::Float(_))) => self.literal(l, ty, true),
                _ => Err(bad()),
            },
            Expr::Ident(n) => match self.consts.get(n.as_str()).cloned() {
                Some((ce, cty)) => self.const_val(ce, &cty),
                None => Err(bad()),
            },
            Expr::Tuple(items) if !items.is_empty() => {
                let Ty::Tuple(tys) = ty else { return Err(bad()) };
                let tys = tys.clone();
                let mut vals = Vec::new();
                for (it, t) in items.iter().zip(tys.iter()) {
                    vals.push(self.const_val(it, t)?);
                }
                Ok(self.context.const_struct(&vals, false).into())
            }
            Expr::Array(items) => {
                let Ty::Fixed(et, n) = ty else { return Err(bad()) };
                if items.len() as u64 != *n {
                    return Err(CgErr("array initializer length does not match the array type".into()));
                }
                let et = (**et).clone();
                let mut vals = Vec::new();
                for it in items {
                    vals.push(self.const_val(it, &et)?);
                }
                self.const_array(&et, &vals)
            }
            Expr::StructLit { name, fields, spread: None } => {
                let Some((decl, _)) = self.structs.get(name).cloned() else { return Err(bad()) };
                let mut vals = Vec::new();
                for (fname, fty) in &decl {
                    let Some((_, fe)) = fields.iter().find(|(n, _)| n == fname) else { return Err(bad()) };
                    vals.push(self.const_val(fe, fty)?);
                }
                Ok(self.context.const_struct(&vals, false).into())
            }
            _ => Err(bad()),
        }
    }

    fn const_array(&mut self, et: &Ty, vals: &[V<'ctx>]) -> R<V<'ctx>> {
        let lt = self.llty(et)?;
        Ok(match lt {
            BasicTypeEnum::IntType(t) => t.const_array(&vals.iter().map(|v| v.into_int_value()).collect::<Vec<_>>()).into(),
            BasicTypeEnum::FloatType(t) => t.const_array(&vals.iter().map(|v| v.into_float_value()).collect::<Vec<_>>()).into(),
            BasicTypeEnum::StructType(t) => t.const_array(&vals.iter().map(|v| v.into_struct_value()).collect::<Vec<_>>()).into(),
            BasicTypeEnum::ArrayType(t) => t.const_array(&vals.iter().map(|v| v.into_array_value()).collect::<Vec<_>>()).into(),
            BasicTypeEnum::PointerType(t) => t.const_array(&vals.iter().map(|v| v.into_pointer_value()).collect::<Vec<_>>()).into(),
            _ => return Err(CgErr("unsupported element type in a constant array".into())),
        })
    }

    fn declare_fn(&mut self, w: &FnWork<'a>) -> R<()> {
        let f = w.decl;
        if !f.generics.0.is_empty() {
            return Err(CgErr(format!("internal error: generic function `{}` reached code generation without being monomorphized", f.name)));
        }
        if f.body.is_none() && f.js_import.is_none() {
            return Err(CgErr("function without a body".into()));
        }
        self.cur_self = w.self_ty.clone();
        let r = self.declare_fn_inner(w);
        self.cur_self = None;
        r
    }

    fn declare_fn_inner(&mut self, w: &FnWork<'a>) -> R<()> {
        let f = w.decl;
        let ptr = self.context.ptr_type(AddressSpace::default());
        let mut lls: Vec<BasicMetadataTypeEnum> = Vec::new();
        let mut params: Vec<ParamInfo<'a>> = Vec::new();
        let mut self_kind = None;
        for (i, p) in f.params.iter().enumerate() {
            if p.name == "self" {
                let Some(sty) = &w.self_ty else { return Err(CgErr("`self` parameter outside of an `impl` block".into())) };
                if i != 0 {
                    return Err(CgErr("`self` must be the first parameter".into()));
                }
                let kind = match p.ownership {
                    OwnershipMod::Borrow => PMode::Ref(false),
                    OwnershipMod::BorrowMut => PMode::Ref(true),
                    _ => PMode::Value,
                };
                lls.push(match kind {
                    PMode::Value => self.llty(sty)?.into(),
                    _ => ptr.into(),
                });
                self_kind = Some(kind);
                continue;
            }
            let t = self.rty(&p.ty);
            let mode = if p.is_variadic {
                PMode::Variadic
            } else {
                match p.ownership {
                    OwnershipMod::Borrow => PMode::Ref(false),
                    OwnershipMod::BorrowMut => PMode::Ref(true),
                    _ => PMode::Value,
                }
            };
            if p.default.is_some() && mode != PMode::Value {
                return Err(CgErr(format!("parameter `{}`: only by-value parameters can have a default value", p.name)));
            }
            match mode {
                PMode::Value => lls.push(self.llty(&t)?.into()),
                PMode::Ref(_) if matches!(t, Ty::DynTrait(..)) => {
                    // `borrow dyn Trait`: a fat pointer
                    lls.push(self.fat_ty().into());
                }
                PMode::Ref(_) => {
                    // the pointee must be a type we can represent
                    self.llty(&t)?;
                    lls.push(ptr.into());
                }
                PMode::Variadic => {
                    self.llty(&t)?;
                    lls.push(self.str_ty().into());
                }
            }
            params.push(ParamInfo { name: p.name.clone(), ty: t, mode, default: p.default.as_ref() });
        }
        if params.iter().enumerate().any(|(i, p)| p.mode == PMode::Variadic && i + 1 != params.len()) {
            return Err(CgErr("a variadic parameter must be the last parameter".into()));
        }
        let ret = f.return_type.as_ref().map(|t| self.rty(t)).unwrap_or(Ty::Unit);
        // `async fn f() -> T` is called as a function returning the future frame (`Future<T>`, a pointer)
        let ret = if f.is_async { Ty::Generic("Future".into(), vec![crate::types::GenericArg::Type(ret)]) } else { ret };
        let ret_lt = if is_unit_like(&ret) { None } else { Some(self.llty(&ret)?) };
        let ft = self.abi_fn_type(ret_lt, &lls);
        let val = self.module.add_function(&Self::fn_symbol(&w.key), ft, None);
        self.fns.insert(w.key.clone(), FnInfo { val, params, ret, self_kind });
        Ok(())
    }

    fn gen_fn(&mut self, w: &FnWork<'a>) -> R<()> {
        let f = w.decl;
        if f.body.is_none() && f.js_import.is_some() {
            return self.gen_import_wrapper(w);
        }
        let (val, params, ret, self_kind) = {
            let i = &self.fns[&w.key];
            (i.val, i.params.clone(), i.ret.clone(), i.self_kind)
        };
        let body = f.body.as_ref().unwrap();
        self.cur_fn = Some(val);
        self.cur_self = w.self_ty.clone();
        self.cur_key = w.key.clone();
        // an `async fn` is compiled like a generator whose single "item" is its result (M4)
        let async_item = if f.is_async { crate::types::future_item(&ret) } else { None };
        let gen_item = match &async_item {
            Some(t) => Some(t.clone()),
            None => crate::types::generator_item(&ret).filter(|_| crate::generator::block_has_yield(body)),
        };
        let abi_ret = ret.clone();
        let ret = async_item.clone().unwrap_or(ret);
        self.async_item = async_item.clone();
        self.tail_calls = if gen_item.is_some() { Default::default() } else { crate::codegen::tail::tail_calls_of(body, is_unit_like(&ret)) };
        self.tail_params = Vec::new();
        self.ret_ty = ret.clone();
        self.locals = vec![HashMap::new()];
        self.drop_frames = vec![drops::DropFrame { scope: true, entries: Vec::new() }];
        self.loops.clear();
        self.dead = false;
        let alloca_bb = self.context.append_basic_block(val, "entry");
        self.alloca_bb = Some(alloca_bb);
        let body_bb = self.context.append_basic_block(val, "body");
        self.position(body_bb);
        if let Some(item) = &gen_item {
            self.gen_prologue(item)?;
        }
        let mut llidx = 0u32;
        self.cur_sret = None;
        if !is_unit_like(&abi_ret) && gen_item.is_none() {
            let rlt = self.llty(&abi_ret)?;
            if self.is_big(rlt) {
                self.cur_sret = Some(val.get_nth_param(0).unwrap().into_pointer_value());
                llidx = 1;
            }
        }
        let mut ref_params: Vec<(usize, String, Ty, PointerValue<'ctx>)> = Vec::new();
        if let Some(kind) = self_kind {
            let sty = w.self_ty.clone().unwrap();
            let pv = val.get_nth_param(llidx).unwrap();
            llidx += 1;
            match kind {
                // `borrow self` / `borrow mut self`: the local IS the caller's value
                // (reads and writes go through the pointer, Document 6 §3).
                PMode::Ref(_) => {
                    ref_params.push((self.tail_params.len(), "self".to_string(), sty, pv.into_pointer_value()));
                    self.tail_params.push(TailSlot::Slot(pv.into_pointer_value())); // replaced by a phi below
                }
                _ => {
                    let slot = self.declare_local("self", &sty)?;
                    let slt = self.llty(&sty)?;
                    let pv = self.abi_param_value(pv, slt)?;
                    self.builder.build_store(slot, pv)?;
                    self.tail_params.push(TailSlot::Slot(slot));
                }
            }
        }
        for p in &params {
            let pv = val.get_nth_param(llidx).unwrap();
            llidx += 1;
            match p.mode {
                PMode::Ref(_) if matches!(p.ty, Ty::DynTrait(..)) => {
                    // `borrow dyn Trait`: the local holds the fat pointer (a `&dyn Trait` value)
                    let rt = Ty::Ref(false, Box::new(p.ty.clone()));
                    let slot = self.declare_local(&p.name, &rt)?;
                    self.builder.build_store(slot, pv)?;
                    self.tail_params.push(TailSlot::Slot(slot));
                }
                PMode::Ref(_) => {
                    ref_params.push((self.tail_params.len(), p.name.clone(), p.ty.clone(), pv.into_pointer_value()));
                    self.tail_params.push(TailSlot::Slot(pv.into_pointer_value())); // replaced by a phi below
                }
                PMode::Value => {
                    let plt = self.llty(&p.ty)?;
                    if gen_item.is_none() && self.is_big(plt) {
                        let slot = pv.into_pointer_value(); // the caller's private copy is the local
                        self.declare_local_at(&p.name, &p.ty, slot);
                        self.tail_params.push(TailSlot::Slot(slot));
                    } else {
                        let slot = self.declare_local(&p.name, &p.ty)?;
                        let pv = self.abi_param_value(pv, plt)?;
                        self.builder.build_store(slot, pv)?;
                        self.tail_params.push(TailSlot::Slot(slot));
                    }
                }
                PMode::Variadic => {
                    let sl = Ty::Ref(false, Box::new(Ty::Array(Box::new(p.ty.clone()))));
                    let slot = self.declare_local(&p.name, &sl)?;
                    self.builder.build_store(slot, pv)?;
                    self.tail_params.push(TailSlot::Slot(slot));
                }
            }
        }
        if gen_item.is_some() {
            // lazy start: the ramp returns the frame before the body runs; dropping a generator
            // that never started drops the parameters it owns
            self.gen_suspend(false, true)?;
        }
        // A self-recursive call in tail position jumps back here (Document 10 §6).
        let loop_bb = self.new_block("tail_loop");
        let entry_edge = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(loop_bb)?;
        self.position(loop_bb);
        self.tail_loop = Some(loop_bb);
        // `borrow` parameters are re-bindable through a phi (Document 10 §6 for `borrow` places).
        for (idx, name, ty, incoming) in ref_params {
            let phi = self.builder.build_phi(incoming.get_type(), &format!("{}.ref", name))?;
            phi.add_incoming(&[(&incoming, entry_edge)]);
            let pv = phi.as_basic_value().into_pointer_value();
            self.locals.last_mut().unwrap().insert(name, (pv, ty));
            self.tail_params[idx] = TailSlot::Phi(phi);
        }
        let (v, bty) = self.gen_block(body)?;
        if gen_item.is_some() {
            if self.builder.get_insert_block().unwrap().get_terminator().is_none() {
                if self.dead || bty == Ty::Never {
                    self.builder.build_unreachable()?;
                } else if async_item.is_some() {
                    // the body's value is the future's result: it goes to the promise
                    self.async_return(if is_unit_like(&ret) { None } else { Some(v) })?;
                    self.builder.build_unreachable()?;
                } else {
                    self.gen_finish_body()?;
                    self.builder.build_unreachable()?;
                }
            }
            self.gen_close()?;
        } else if self.builder.get_insert_block().unwrap().get_terminator().is_none() {
            if self.dead || bty == Ty::Never {
                self.builder.build_unreachable()?;
            } else if is_unit_like(&ret) {
                self.emit_frames_from(0)?;
                self.builder.build_return(None)?;
            } else {
                self.emit_frames_from(0)?;
                self.abi_return(v)?;
            }
        }
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_sret = None;
        self.cur_fn = None;
        self.cur_self = None;
        self.tail_loop = None;
        self.tail_calls.clear();
        self.async_item = None;
        Ok(())
    }

    /// The C `main`: calls `mtn_main`; for `fn main() -> Result<(), E>` an
    /// `Err` becomes exit code 1 (Document 19/24 show Result-returning mains).
    fn gen_main_wrapper(&mut self) -> R<()> {
        let Some(info) = self.fns.get("main") else {
            if self.is_wasm() && !self.export_sigs.is_empty() {
                // a library module: no `main`; `_start` of the runtime calls this and gets 0
                let ft = self.context.i32_type().fn_type(&[], false);
                let w = self.module.add_function("__mtn_main", ft, None);
                let bb = self.context.append_basic_block(w, "entry");
                self.builder.position_at_end(bb);
                self.builder.build_return(Some(&self.context.i32_type().const_zero()))?;
                return Ok(());
            }
            if self.is_wasm() {
                return Err(CgErr("no `fn main()` and no `export fn` found: a wasm module needs an entry point or at least one `export` item".into()));
            }
            return Err(CgErr("no `fn main()` found: a program needs an entry point".into()));
        };
        let (mainf, ret, nparams) = (info.val, info.ret.clone(), info.params.len());
        if nparams != 0 {
            return Err(CgErr("`fn main` must take no parameters".into()));
        }
        let ft = self.context.i32_type().fn_type(&[], false);
        let w = self.module.add_function(if self.is_wasm() { "__mtn_main" } else { "main" }, ft, None);
        let bb = self.context.append_basic_block(w, "entry");
        self.cur_fn = Some(w);
        self.builder.position_at_end(bb);
        // `async fn main()`: the executor runs the frame; the result is then treated like a sync `main`'s
        let async_main = crate::types::future_item(&ret);
        let ret = async_main.clone().unwrap_or(ret);
        // a program that uses tasks/threads starts the runtime first and waits for every task after `main`
        let uses_rt = async_main.is_some()
            || self.module.get_function("__mtn_rt_spawn").is_some()
            || self.module.get_function("__mtn_rt_spawn_future").is_some()
            || self.module.get_function("__mtn_rt_spawn_os").is_some()
            || self.module.get_function("__mtn_rt_pin_to_core").is_some()
            || self.module.get_function("__mtn_rt_actor_new").is_some()
            || self.module.get_function("__mtn_rt_actor_send").is_some();
        if uses_rt {
            let init = self.get_extern("__mtn_rt_init", None, &[], false);
            self.builder.build_call(init, &[], "")?;
        }
        if async_main.is_some() && self.is_wasm() && self.async_main_host() {
            // under the host the program ends through `settle(0, code)` (Document 21 §9.13 item 5): `main` runs as a task
            let ptrt = self.context.ptr_type(AddressSpace::default());
            let hdl = self.builder.build_call(mainf, &[], "main_future")?;
            let ValueKind::Basic(hdl) = hdl.try_as_basic_value() else { return Err(CgErr("internal: async main handle".into())) };
            let (poll, take, destroy) = (self.fut_poll_fn()?, self.fut_take_fn(&ret)?, self.fut_destroy_fn()?);
            let (size, rdrop) = self.task_result_info(&ret)?;
            let (saved_fn, saved_key, saved_alloca, saved_bb) = (self.cur_fn, self.cur_key.clone(), self.alloca_bb, self.builder.get_insert_block());
            let done = self.main_done_fn(&ret)?;
            self.cur_fn = saved_fn;
            self.cur_key = saved_key;
            self.alloca_bb = saved_alloca;
            if let Some(bb) = saved_bb {
                self.builder.position_at_end(bb);
            }
            let ut = self.usize_ty();
            let f = self.get_extern("__mtn_rt_main_async", None, &[ptrt.into(), ptrt.into(), ptrt.into(), ptrt.into(), ut.into(), ptrt.into(), ptrt.into()], false);
            self.builder.build_call(
                f,
                &[
                    hdl.into(),
                    poll.as_global_value().as_pointer_value().into(),
                    take.as_global_value().as_pointer_value().into(),
                    destroy.as_global_value().as_pointer_value().into(),
                    ut.const_int(size, false).into(),
                    rdrop.into(),
                    done.as_global_value().as_pointer_value().into(),
                ],
                "",
            )?;
            self.builder.build_return(Some(&self.context.i32_type().const_zero()))?;
            self.cur_fn = None;
            return Ok(());
        }
        let call_val: Option<BasicValueEnum<'ctx>> = if async_main.is_some() {
            let ptrt = self.context.ptr_type(AddressSpace::default());
            let hdl = self.builder.build_call(mainf, &[], "main_future")?;
            let ValueKind::Basic(hdl) = hdl.try_as_basic_value() else { return Err(CgErr("internal: async main handle".into())) };
            let (poll, take, destroy) = (self.fut_poll_fn()?, self.fut_take_fn(&ret)?, self.fut_destroy_fn()?);
            let (size, rdrop) = self.task_result_info(&ret)?;
            let unit = is_unit_like(&ret) || ret == Ty::Never;
            let out = if unit {
                ptrt.const_null()
            } else {
                let lt = self.llty(&ret)?;
                self.builder.build_alloca(lt, "main_result")?
            };
            let ut = self.usize_ty();
            let f = self.get_extern("__mtn_rt_block_on", None, &[ptrt.into(), ptrt.into(), ptrt.into(), ptrt.into(), ut.into(), ptrt.into(), ptrt.into()], false);
            self.builder.build_call(
                f,
                &[
                    hdl.into(),
                    poll.as_global_value().as_pointer_value().into(),
                    take.as_global_value().as_pointer_value().into(),
                    destroy.as_global_value().as_pointer_value().into(),
                    ut.const_int(size, false).into(),
                    rdrop.into(),
                    out.into(),
                ],
                "",
            )?;
            if unit { None } else { Some(self.load(out, &ret)?) }
        } else {
            let call = self.builder.build_call(mainf, &[], "")?;
            match call.try_as_basic_value() {
                ValueKind::Basic(v) => Some(v),
                _ => None,
            }
        };
        if uses_rt {
            let sd = self.get_extern("__mtn_rt_shutdown", None, &[], false);
            self.builder.build_call(sd, &[], "")?;
        }
        let i32t = self.context.i32_type();
        match &ret {
            Ty::Unit | Ty::Never => {
                self.builder.build_return(Some(&i32t.const_zero()))?;
            }
            Ty::ResultTy(ok, _) if **ok == Ty::Unit => {
                let v = call_val.ok_or_else(|| CgErr("internal: main result".into()))?;
                // the error value (e.g. a `String`) is dropped before the process exits
                if self.needs_drop(&ret) {
                    let lt = self.llty(&ret)?;
                    let tmp = self.builder.build_alloca(lt, "main_result_drop")?;
                    self.builder.build_store(tmp, v)?;
                    let g = self.drop_glue(&ret)?;
                    self.builder.build_call(g, &[tmp.into()], "")?;
                }
                let tag = self.builder.build_extract_value(v.into_struct_value(), 0, "tag")?.into_int_value();
                let is_err = self.builder.build_int_compare(IntPredicate::NE, tag, i32t.const_zero(), "is_err")?;
                let code = self.builder.build_select(is_err, i32t.const_int(1, false), i32t.const_zero(), "code")?;
                self.builder.build_return(Some(&code))?;
            }
            other => return Err(CgErr(format!("`fn main` must return `()` or `Result<(), E>`, found `{}`", other))),
        }
        self.cur_fn = None;
        Ok(())
    }
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    /// `i32 __mtn_main_done(ptr result)`: the exit code of an `async fn main` that runs as a host task: the result is
    /// moved out of the task's slot, an `Err` value is dropped, and `Err` is exit code 1 (as for a synchronous `main`).
    fn main_done_fn(&mut self, ret: &Ty) -> R<FunctionValue<'ctx>> {
        let ptrt = self.context.ptr_type(AddressSpace::default());
        let i32t = self.context.i32_type();
        let fd = self.module.add_function("__mtn_main_done", i32t.fn_type(&[ptrt.into()], false), None);
        let alloca_bb = self.context.append_basic_block(fd, "entry");
        let body_bb = self.context.append_basic_block(fd, "body");
        self.cur_fn = Some(fd);
        self.cur_key = "__mtn_main_done".into();
        self.cur_sret = None;
        self.alloca_bb = Some(alloca_bb);
        self.dead = false;
        self.position(body_bb);
        let res = fd.get_nth_param(0).unwrap().into_pointer_value();
        match ret {
            Ty::Unit | Ty::Never => {
                self.builder.build_return(Some(&i32t.const_zero()))?;
            }
            Ty::ResultTy(ok, _) if **ok == Ty::Unit => {
                let v = self.load(res, ret)?;
                if self.needs_drop(ret) {
                    let lt = self.llty(ret)?;
                    let tmp = self.builder.build_alloca(lt, "main_result_drop")?;
                    self.builder.build_store(tmp, v)?;
                    let g = self.drop_glue(ret)?;
                    self.builder.build_call(g, &[tmp.into()], "")?;
                }
                let tag = self.builder.build_extract_value(v.into_struct_value(), 0, "tag")?.into_int_value();
                let is_err = self.builder.build_int_compare(IntPredicate::NE, tag, i32t.const_zero(), "is_err")?;
                let code = self.builder.build_select(is_err, i32t.const_int(1, false), i32t.const_zero(), "code")?;
                self.builder.build_return(Some(&code))?;
            }
            other => return Err(CgErr(format!("`fn main` must return `()` or `Result<(), E>`, found `{}`", other))),
        }
        self.alloca_builder.position_at_end(alloca_bb);
        self.alloca_builder.build_unconditional_branch(body_bb)?;
        self.cur_fn = None;
        Ok(fd)
    }
}

/// Owned copy of an enum layout (so callers can use it while mutating `self`).
pub struct EnumLayoutRef<'ctx> {
    pub llty: StructType<'ctx>,
    pub variants: Vec<StructType<'ctx>>,
}

mod bigagg;
pub mod callback;
pub mod export;
pub mod boundary;
pub use boundary::{BNode, BT};
pub use export::{bkind_of, BKind, ExportSig, ImportSig, WasmInterface};
mod closure;
mod drops;
mod dynamic;
mod expr;
mod generator;
mod locks;
mod channels;
mod task;
mod actor;
mod print;
pub(crate) mod tail;
