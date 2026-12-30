//! The boundary types of Document 21 §9.12 (Phase 15, milestone M5): classification of a Mountain type, the memory
//! layout descriptors the JS glue uses to read and write a value in linear memory, and the TypeScript types.
//!
//! A *plain* type (number, `bool`, `char`, `String`, numeric array) crosses as wasm values (see `export.rs`). Every
//! other boundary type crosses as a **memory image**: the exact bytes the compiled code holds for the value (the LLVM
//! layout; `String`/arrays are the `{ptr, len, cap}` handle). The glue allocates the image with `__mtn_alloc`, fills
//! it field by field from a JS value (allocating every inner buffer with `__mtn_alloc` too) and the wrapper simply
//! `load`s the value, which takes ownership of all those buffers; in the other direction the wrapper `store`s the
//! value and the glue reads it and frees every buffer, exactly as the drop glue would. The layout is computed here
//! from LLVM's own target data, so the glue never guesses a size or an offset.

use super::*;
use crate::types::GenericArg;

/// A classified boundary type.
#[derive(Clone, Debug)]
pub struct BNode {
    pub ty: Ty,
    pub bt: BT,
}

#[derive(Clone, Debug)]
pub enum BT {
    Unit,
    Bool,
    Char,
    Int { bits: u32, signed: bool, ptr_sized: bool },
    F32,
    F64,
    Str,
    Arr { elem: Box<BNode>, fixed: Option<u64> },
    Tuple(Vec<BNode>),
    Opt(Box<BNode>),
    Res(Box<BNode>, Box<BNode>),
    Struct { ts: String, display: String, fields: Vec<(String, BNode)> },
    Enum { ts: String, display: String, variants: Vec<(String, Vec<BNode>)> },
    Boxed(Box<BNode>),
    /// a function value (`fn(A, ..) -> R`); only as a direct parameter; `sig` indexes the module's callback signatures
    Fn { params: Vec<BNode>, ret: Box<BNode>, sig: usize },
}

impl BNode {
    pub fn is_numeric_leaf(&self) -> bool {
        matches!(self.bt, BT::Int { bits, .. } if bits <= 64) || matches!(self.bt, BT::F32 | BT::F64)
    }

    /// `true` for a C-like enum (no variant has a payload): a string union on the JS side
    pub fn is_c_like(&self) -> bool {
        matches!(&self.bt, BT::Enum { variants, .. } if variants.iter().all(|(_, f)| f.is_empty()))
    }

    /// The JS typed-array class of a numeric array's element, if the element is a number of at most 64 bits.
    pub fn typed_array_class(&self) -> Option<&'static str> {
        Some(match &self.bt {
            BT::Int { bits: 8, signed: true, .. } => "Int8Array",
            BT::Int { bits: 8, signed: false, .. } => "Uint8Array",
            BT::Int { bits: 16, signed: true, .. } => "Int16Array",
            BT::Int { bits: 16, signed: false, .. } => "Uint16Array",
            BT::Int { bits: 32, signed: true, .. } => "Int32Array",
            BT::Int { bits: 32, signed: false, .. } => "Uint32Array",
            BT::Int { bits: 64, signed: true, .. } => "BigInt64Array",
            BT::Int { bits: 64, signed: false, .. } => "BigUint64Array",
            BT::F32 => "Float32Array",
            BT::F64 => "Float64Array",
            _ => return None,
        })
    }
}

/// `Pair$i32$String`-style mangled names and module paths become a TypeScript identifier.
fn ts_ident(display: &str) -> String {
    let mut s = String::new();
    let mut last_us = false;
    for c in display.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
            last_us = false;
        } else if !last_us {
            s.push('_');
            last_us = true;
        }
    }
    s.trim_matches('_').to_string()
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    /// Classifies `ty` as a boundary type (Document 21 §9.12). `ctx` is `export` or `import "js"` for the messages.
    /// `top` is true for a parameter/result type (where `()` and, for a result, `Result` are allowed).
    pub(super) fn classify_boundary(&mut self, ty: &Ty, ctx: &str, is_result: bool) -> Result<BNode, String> {
        let mut stack = Vec::new();
        let n = self.classify_in(ty, ctx, &mut stack, if is_result { Pos::Result } else { Pos::Param })?;
        Ok(n)
    }

    fn cannot(&self, ctx: &str, ty: &Ty, why: &str) -> String {
        format!("{} functions cannot use `{}` here: {}", ctx, crate::resolve::demangle(&ty.to_string()), why)
    }

    fn classify_in(&mut self, ty: &Ty, ctx: &str, stack: &mut Vec<String>, pos: Pos) -> Result<BNode, String> {
        let mk = |bt: BT| Ok(BNode { ty: ty.clone(), bt });
        let nested = |p: Pos| if p == Pos::Inner { Pos::Inner } else { Pos::Inner };
        match ty {
            Ty::Unit => {
                if pos == Pos::Inner {
                    return Err(self.cannot(ctx, ty, "`()` has no value to carry here (it is allowed as a result and as the `Ok` type of a `Result`)"));
                }
                if pos == Pos::Param {
                    return Err(self.cannot(ctx, ty, "a `()` parameter has no value to pass"));
                }
                mk(BT::Unit)
            }
            Ty::Bool => mk(BT::Bool),
            Ty::Char => mk(BT::Char),
            Ty::I8 => mk(BT::Int { bits: 8, signed: true, ptr_sized: false }),
            Ty::U8 => mk(BT::Int { bits: 8, signed: false, ptr_sized: false }),
            Ty::I16 => mk(BT::Int { bits: 16, signed: true, ptr_sized: false }),
            Ty::U16 => mk(BT::Int { bits: 16, signed: false, ptr_sized: false }),
            Ty::I32 => mk(BT::Int { bits: 32, signed: true, ptr_sized: false }),
            Ty::U32 => mk(BT::Int { bits: 32, signed: false, ptr_sized: false }),
            Ty::Isize => mk(BT::Int { bits: 32, signed: true, ptr_sized: true }),
            Ty::Usize => mk(BT::Int { bits: 32, signed: false, ptr_sized: true }),
            Ty::I64 => mk(BT::Int { bits: 64, signed: true, ptr_sized: false }),
            Ty::U64 => mk(BT::Int { bits: 64, signed: false, ptr_sized: false }),
            Ty::I128 => mk(BT::Int { bits: 128, signed: true, ptr_sized: false }),
            Ty::U128 => mk(BT::Int { bits: 128, signed: false, ptr_sized: false }),
            Ty::F32 => mk(BT::F32),
            Ty::F64 => mk(BT::F64),
            Ty::StringTy => mk(BT::Str),
            Ty::Array(e) => {
                let en = self.classify_in(e, ctx, stack, nested(pos))?;
                mk(BT::Arr { elem: Box::new(en), fixed: None })
            }
            Ty::Fixed(e, n) => {
                let en = self.classify_in(e, ctx, stack, nested(pos))?;
                mk(BT::Arr { elem: Box::new(en), fixed: Some(*n) })
            }
            Ty::Tuple(ts) => {
                if ts.len() > 12 {
                    return Err(self.cannot(ctx, ty, &format!("a tuple crosses the boundary with at most 12 elements, this one has {}", ts.len())));
                }
                let mut v = Vec::new();
                for t in ts {
                    v.push(self.classify_in(t, ctx, stack, nested(pos))?);
                }
                mk(BT::Tuple(v))
            }
            Ty::OptionTy(inner) => {
                if matches!(**inner, Ty::Unit) {
                    return Err(self.cannot(ctx, ty, "`Option<()>`: the JavaScript side cannot tell them apart"));
                }
                if matches!(**inner, Ty::OptionTy(_)) {
                    return Err(self.cannot(ctx, ty, "`Option<Option<T>>`: the JavaScript side cannot tell them apart"));
                }
                let n = self.classify_in(inner, ctx, stack, nested(pos))?;
                mk(BT::Opt(Box::new(n)))
            }
            Ty::ResultTy(ok, err) => {
                if pos != Pos::Result {
                    return Err(self.cannot(ctx, ty, "`Result` can only be the return type of a function (an `Err` becomes a thrown `MountainError`)"));
                }
                let okn = if matches!(**ok, Ty::Unit) { BNode { ty: Ty::Unit, bt: BT::Unit } } else { self.classify_in(ok, ctx, stack, Pos::Inner)? };
                let en = self.classify_in(err, ctx, stack, Pos::Inner)?;
                mk(BT::Res(Box::new(okn), Box::new(en)))
            }
            Ty::Named(n) => self.classify_named(ty, n, ctx, stack),
            Ty::Generic(n, args) if n == "Box" => match args.as_slice() {
                [GenericArg::Type(inner)] if !matches!(inner, Ty::DynTrait(..)) => {
                    let en = self.classify_in(inner, ctx, stack, nested(pos))?;
                    mk(BT::Boxed(Box::new(en)))
                }
                [GenericArg::Type(Ty::DynTrait(..)), ..] => {
                    Err(self.cannot(ctx, ty, "`Box<dyn Trait>` has no JavaScript form (function values of this kind arrive with Phase 16 (A2); use a `fn(A, …) -> R` value for a callback)"))
                }
                _ => Err(self.cannot(ctx, ty, "a `Box` with its own allocator cannot cross the boundary")),
            },
            Ty::Generic(n, _) if matches!(n.as_str(), "Rc" | "Arc" | "Weak") => {
                Err(self.cannot(ctx, ty, "`Rc`, `Arc` and `Weak` share ownership, which JavaScript cannot represent"))
            }
            Ty::Generic(n, _) if matches!(n.as_str(), "Vec" | "HashMap" | "BTreeMap" | "HashSet" | "BTreeSet" | "VecDeque") => {
                Err(self.cannot(ctx, ty, "library collections cross the boundary after `std::collections` exists (Phase 16, Document 21 §9.12 item 9)"))
            }
            Ty::Generic(..) => Err(self.cannot(ctx, ty, "this type is not a boundary type")),
            Ty::Ref(..) => Err(self.cannot(ctx, ty, "references (`borrow`, `ref`) cannot cross the boundary: pass the value itself")),
            Ty::RawPtr(..) => Err(self.cannot(ctx, ty, "raw pointers cannot cross the boundary")),
            Ty::DynTrait(..) => Err(self.cannot(ctx, ty, "`dyn Trait` cannot cross the boundary (function values of this kind arrive with Phase 16 (A2); use a `fn(A, …) -> R` value for a callback)")),
            Ty::Fn(ps, r) => {
                if pos != Pos::Param {
                    return Err(self.cannot(ctx, ty, "a function value can only be a direct parameter (not a result, a field, an element or an argument of another function value)"));
                }
                let mut params = Vec::new();
                for t in ps {
                    params.push(self.classify_in(t, ctx, stack, Pos::Inner)?);
                }
                let ret = if matches!(**r, Ty::Unit) { BNode { ty: Ty::Unit, bt: BT::Unit } } else { self.classify_in(r, ctx, stack, Pos::Inner)? };
                let sig = self.register_callback(ty, &params, &ret).map_err(|e| self.cannot(ctx, ty, &e))?;
                mk(BT::Fn { params, ret: Box::new(ret), sig })
            }
            other => Err(self.cannot(ctx, other, "this type is not a boundary type")),
        }
    }

    fn classify_named(&mut self, ty: &Ty, n: &str, ctx: &str, stack: &mut Vec<String>) -> Result<BNode, String> {
        let display = crate::resolve::demangle(&ty.to_string());
        if self.drop_impl_key(n).is_some() {
            return Err(self.cannot(ctx, ty, "a type with a `Drop` implementation cannot be created on the other side"));
        }
        if let Some(pos) = stack.iter().position(|s| s == n) {
            let mut cyc: Vec<String> = stack[pos..].iter().map(|s| crate::resolve::demangle(s)).collect();
            cyc.push(display.clone());
            return Err(self.cannot(ctx, ty, &format!("a type that contains itself is not a boundary type ({})", cyc.join(" -> "))));
        }
        let ts = ts_ident(&display);
        if let Some((fields, is_tuple)) = self.structs.get(n).cloned() {
            let (svis, fvis) = self.type_vis.get(n).cloned().unwrap_or((Visibility::Pub, Vec::new()));
            if svis != Visibility::Pub && self.type_vis.contains_key(n) {
                return Err(self.cannot(ctx, ty, &format!("exported type `{}` is not `pub`", display)));
            }
            stack.push(n.to_string());
            let mut out = Vec::new();
            for (i, (fname, fty)) in fields.iter().enumerate() {
                let shown = if is_tuple { format!("_{}", fname) } else { fname.clone() };
                if self.type_vis.contains_key(n) && fvis.get(i).copied().unwrap_or(Visibility::Private) != Visibility::Pub {
                    stack.pop();
                    return Err(format!("exported type `{}` has a private field `{}`", display.rsplit("::").next().unwrap_or(&display), fname));
                }
                match self.classify_in(fty, ctx, stack, Pos::Inner) {
                    Ok(b) => out.push((shown, b)),
                    Err(e) => {
                        stack.pop();
                        return Err(e);
                    }
                }
            }
            stack.pop();
            return Ok(BNode { ty: ty.clone(), bt: BT::Struct { ts, display, fields: out } });
        }
        if let Some(variants) = self.enums.get(n).cloned() {
            if self.type_vis.contains_key(n) && self.type_vis[n].0 != Visibility::Pub {
                return Err(self.cannot(ctx, ty, &format!("exported type `{}` is not `pub`", display)));
            }
            stack.push(n.to_string());
            let mut out = Vec::new();
            for (vname, tys) in &variants {
                let mut fs = Vec::new();
                for t in tys {
                    match self.classify_in(t, ctx, stack, Pos::Inner) {
                        Ok(b) => fs.push(b),
                        Err(e) => {
                            stack.pop();
                            return Err(e);
                        }
                    }
                }
                out.push((vname.clone(), fs));
            }
            stack.pop();
            return Ok(BNode { ty: ty.clone(), bt: BT::Enum { ts, display, variants: out } });
        }
        Err(self.cannot(ctx, ty, "this type is not a boundary type"))
    }

    // ------------------------------------------------------------------------------------------ layout descriptors

    /// A JavaScript object literal describing the memory image of `node` (see the module comment).
    pub(super) fn layout_js(&mut self, node: &BNode) -> R<String> {
        let (size, align) = self.size_align(node)?;
        let sa = format!("s:{},a:{}", size, align);
        Ok(match &node.bt {
            BT::Unit => "{k:\"unit\",s:0,a:1}".to_string(),
            BT::Bool => format!("{{k:\"bool\",{sa}}}"),
            BT::Char => format!("{{k:\"char\",{sa}}}"),
            BT::Int { bits, signed, .. } => format!("{{k:\"{}{}\",{sa}}}", if *signed { "i" } else { "u" }, bits),
            BT::F32 => format!("{{k:\"f32\",{sa}}}"),
            BT::F64 => format!("{{k:\"f64\",{sa}}}"),
            BT::Str => format!("{{k:\"str\",{sa}}}"),
            BT::Arr { elem, fixed } => {
                let e = self.layout_js(elem)?;
                let cls = match elem.typed_array_class() {
                    Some(c) => format!("\"{}\"", c),
                    None => "null".to_string(),
                };
                let n = match fixed {
                    Some(n) => n.to_string(),
                    None => "null".to_string(),
                };
                format!("{{k:\"arr\",{sa},e:{e},n:{n},cls:{cls}}}")
            }
            BT::Tuple(ts) => {
                let lt = self.llty(&node.ty)?.into_struct_type();
                let mut fs = Vec::new();
                for (i, t) in ts.iter().enumerate() {
                    let off = self.td.offset_of_element(&lt, i as u32).unwrap_or(0);
                    fs.push(format!("[{},{}]", off, self.layout_js(t)?));
                }
                format!("{{k:\"tup\",{sa},f:[{}]}}", fs.join(","))
            }
            BT::Struct { fields, .. } => {
                let lt = self.llty(&node.ty)?.into_struct_type();
                let mut fs = Vec::new();
                for (i, (name, t)) in fields.iter().enumerate() {
                    let off = self.td.offset_of_element(&lt, i as u32).unwrap_or(0);
                    fs.push(format!("[{},{},{}]", js_str(name), off, self.layout_js(t)?));
                }
                format!("{{k:\"struct\",{sa},f:[{}]}}", fs.join(","))
            }
            BT::Opt(inner) => {
                let v = self.enum_variants_js(&node.ty, &[("Some".to_string(), vec![(**inner).clone()]), ("None".to_string(), vec![])])?;
                format!("{{k:\"opt\",{sa},v:{v}}}")
            }
            BT::Res(ok, err) => {
                let okv = if matches!(ok.bt, BT::Unit) { vec![] } else { vec![(**ok).clone()] };
                let v = self.enum_variants_js(&node.ty, &[("Ok".to_string(), okv), ("Err".to_string(), vec![(**err).clone()])])?;
                format!("{{k:\"res\",{sa},v:{v}}}")
            }
            BT::Enum { variants, .. } => {
                let vs: Vec<(String, Vec<BNode>)> = variants.clone();
                let v = self.enum_variants_js(&node.ty, &vs)?;
                let cl = node.is_c_like();
                format!("{{k:\"enum\",{sa},cl:{cl},v:{v}}}")
            }
            BT::Boxed(inner) => {
                let e = self.layout_js(inner)?;
                format!("{{k:\"box\",{sa},e:{e}}}")
            }
            BT::Fn { .. } => format!("{{k:\"fn\",{sa}}}"),
        })
    }

    /// `[ {n:"Some", f:[[off, desc], ...]}, ... ]`; the tag of a variant is its index (tag at offset 0, `i32`).
    fn enum_variants_js(&mut self, ty: &Ty, variants: &[(String, Vec<BNode>)]) -> R<String> {
        let layout = self.enum_layout(ty)?;
        let po = self.td.offset_of_element(&layout.llty, 1).unwrap_or(8);
        let mut out = Vec::new();
        for (i, (name, fields)) in variants.iter().enumerate() {
            let vst = layout.variants[i];
            let mut fs = Vec::new();
            for (k, f) in fields.iter().enumerate() {
                let off = po + self.td.offset_of_element(&vst, k as u32).unwrap_or(0);
                fs.push(format!("[{},{}]", off, self.layout_js(f)?));
            }
            out.push(format!("{{n:{},f:[{}]}}", js_str(name), fs.join(",")));
        }
        Ok(format!("[{}]", out.join(",")))
    }

    /// (size, alignment) of the image of `node`: what `alloc`/`dealloc` use for it.
    pub(super) fn size_align(&mut self, node: &BNode) -> R<(u64, u64)> {
        if matches!(node.bt, BT::Unit) {
            return Ok((0, 1));
        }
        let lt = self.llty(&node.ty)?;
        Ok((self.td.get_abi_size(&lt), (self.td.get_abi_alignment(&lt) as u64).max(1)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pos {
    Param,
    Result,
    Inner,
}

pub(super) fn js_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

// ---------------------------------------------------------------------------------------------- TypeScript types

/// The TypeScript type of a value; named types are declared separately (`collect_decls`).
/// `input` selects the form accepted by an exported function (numeric arrays also as plain arrays, `null`/`undefined`).
pub fn ts_type(n: &BNode, input: bool) -> String {
    match &n.bt {
        BT::Unit => "void".into(),
        BT::Bool => "boolean".into(),
        BT::Char | BT::F32 | BT::F64 => "number".into(),
        BT::Int { bits, .. } => if *bits >= 64 { "bigint" } else { "number" }.into(),
        BT::Str => "string".into(),
        BT::Arr { elem, .. } => match elem.typed_array_class() {
            Some(c) => {
                if input {
                    format!("{} | {}[]", c, if matches!(elem.bt, BT::Int { bits: 64, .. }) { "bigint" } else { "number" })
                } else {
                    c.to_string()
                }
            }
            None => {
                let e = ts_type(elem, input);
                if e.contains(' ') && !e.starts_with('[') && !e.starts_with('(') {
                    format!("({})[]", e)
                } else {
                    format!("{}[]", e)
                }
            }
        },
        BT::Tuple(ts) => format!("[{}]", ts.iter().map(|t| ts_type(t, input)).collect::<Vec<_>>().join(", ")),
        BT::Opt(inner) => format!("{} | null{}", ts_type(inner, input), if input { " | undefined" } else { "" }),
        BT::Res(ok, _) => ts_type(ok, input),
        BT::Struct { ts, .. } | BT::Enum { ts, .. } => ts.clone(),
        BT::Boxed(inner) => ts_type(inner, input),
        BT::Fn { params, ret, .. } => {
            // `input`: a JS function goes in (it receives the values as the glue produces them and returns what the glue accepts);
            // otherwise a Mountain closure goes out to JS (the other way round) and must be freed
            let ps: Vec<String> = params.iter().enumerate().map(|(i, p)| format!("a{}: {}", i, ts_type(p, !input))).collect();
            let r = ts_type(ret, input);
            let f = format!("({}) => {}", ps.join(", "), r);
            if input { format!("({})", f) } else { format!("MountainClosure<{}>", f) }
        }
    }
}

/// The TypeScript declarations of every named type reachable from `n` (interfaces and unions), deduplicated by name.
pub fn collect_decls(n: &BNode, out: &mut Vec<(String, String)>) {
    match &n.bt {
        BT::Arr { elem, .. } | BT::Opt(elem) | BT::Boxed(elem) => collect_decls(elem, out),
        BT::Tuple(ts) => ts.iter().for_each(|t| collect_decls(t, out)),
        BT::Fn { params, ret, .. } => {
            params.iter().for_each(|t| collect_decls(t, out));
            collect_decls(ret, out);
        }
        BT::Res(a, b) => {
            collect_decls(a, out);
            collect_decls(b, out);
        }
        BT::Struct { ts, display, fields } => {
            if out.iter().any(|(k, _)| k == ts) {
                return;
            }
            out.push((ts.clone(), String::new()));
            for (_, f) in fields {
                collect_decls(f, out);
            }
            let mut s = format!("/** Mountain `struct {}` */\nexport interface {} {{\n", display, ts);
            for (f, t) in fields {
                s.push_str(&format!("  {}: {};\n", f, ts_type(t, false)));
            }
            s.push_str("}\n");
            let slot = out.iter_mut().find(|(k, _)| k == ts).unwrap();
            slot.1 = s;
        }
        BT::Enum { ts, display, variants } => {
            if out.iter().any(|(k, _)| k == ts) {
                return;
            }
            out.push((ts.clone(), String::new()));
            for (_, fs) in variants {
                for f in fs {
                    collect_decls(f, out);
                }
            }
            let s = if n.is_c_like() {
                format!("/** Mountain `enum {}` */\nexport type {} = {};\n", display, ts, variants.iter().map(|(v, _)| js_str(v)).collect::<Vec<_>>().join(" | "))
            } else {
                let alts: Vec<String> = variants
                    .iter()
                    .map(|(v, fs)| {
                        let mut parts = vec![format!("tag: {}", js_str(v))];
                        for (i, f) in fs.iter().enumerate() {
                            parts.push(format!("_{}: {}", i, ts_type(f, false)));
                        }
                        format!("{{ {} }}", parts.join("; "))
                    })
                    .collect();
                format!("/** Mountain `enum {}` */\nexport type {} =\n  | {};\n", display, ts, alts.join("\n  | "))
            };
            let slot = out.iter_mut().find(|(k, _)| k == ts).unwrap();
            slot.1 = s;
        }
        _ => {}
    }
}
