//! Compile-time rules of `export fn` and `import "js" fn` (Document 21 §9.3, §9.5a, §9.12 items 1-8).
//!
//! The rules run on the flat, name-resolved program of the **root package** (the exports of dependencies are not
//! re-exported, §9.3), for both targets: a source that is wrong for wasm is also wrong when it is built for native, so
//! "the same source builds for both targets" never depends on the target chosen.
//! Marshaling itself (the glue, the ABI) is built on top of these rules in later milestones.

use crate::ast::*;
use crate::resolve::{demangle, plain_name, ResolveInfo};
use std::collections::HashMap;

/// `true` for items of the package being built (a dependency lives below a path segment `@<name>`).
fn in_root_package(it: &Item) -> bool {
    match &it.module {
        Some(p) => !p.first().map_or(false, |s| s.starts_with('@')),
        None => true,
    }
}

pub fn check(program: &Program, info: &ResolveInfo) -> Vec<String> {
    let mut errors = Vec::new();
    let mut structs: HashMap<&str, &StructDecl> = HashMap::new();
    let mut enums: HashMap<&str, &EnumDecl> = HashMap::new();
    for it in &program.items {
        match &it.kind {
            ItemKind::Struct(s) => {
                structs.insert(s.name.as_str(), s);
            }
            ItemKind::Enum(e) => {
                enums.insert(e.name.as_str(), e);
            }
            _ => {}
        }
    }
    let world = World { structs, enums };
    let place = |it: &Item| -> String {
        let path: Vec<String> = it.module.as_ref().map(|m| m.to_vec()).unwrap_or_default();
        match info.files.get(&path).and_then(|f| f.clone()) {
            Some(f) if !f.is_empty() => format!("{}:{}", f, it.span),
            _ => format!("{}", it.span),
        }
    };
    let mut seen: HashMap<String, String> = HashMap::new();
    for it in &program.items {
        let ItemKind::Fn(f) = &it.kind else { continue };
        if !(f.is_export || f.js_import.is_some()) || !in_root_package(it) {
            continue;
        }
        let plain = plain_name(&f.name);
        // the two halves of an `import "js" async fn` are named after the function the user wrote
        let name = plain.strip_prefix("__js_start_").or_else(|| plain.strip_prefix("__js_finish_")).map(|n| n.to_string()).unwrap_or(plain);
        let what = if f.is_export { "export" } else { "import \"js\"" };
        let at = place(it);
        let mut bad = |msg: String| errors.push(format!("error: {} --> {}", msg, at));
        if f.is_export {
            if !f.generics.0.is_empty() {
                bad(format!("`export` functions cannot be generic: `{}` has type parameters; export a concrete wrapper function instead (Document 21 §9.3)", name));
            }
            if f.body.as_ref().map_or(false, crate::generator::block_has_yield) || matches!(&f.return_type, Some(Type::Named(n, _)) if n == "Generator") {
                bad(format!("`export` functions cannot be generators: `{}` yields; export a function that collects the values instead (Document 21 §9.3)", name));
            }
        } else if !f.generics.0.is_empty() {
            bad(format!("`import \"js\"` functions cannot be generic: `{}` has type parameters (Document 21 §9.5a)", name));
        }
        for p in &f.params {
            match p.ownership {
                OwnershipMod::Borrow | OwnershipMod::BorrowMut => bad(format!("`{}` functions cannot take `borrow` parameters: parameter `{}` of `{}` must be passed by value (Document 21 §9.3)", what, p.name, name)),
                _ => {}
            }
            if p.is_variadic {
                bad(format!("`{}` functions cannot have variadic parameters: `...{}` of `{}` (Document 21 §9.3)", what, p.name, name));
            }
            if p.default.is_some() {
                bad(format!("`{}` functions cannot have default parameter values: `{}` of `{}` (Document 21 §9.3)", what, p.name, name));
            }
            let generic_names: Vec<&str> = f.generics.0.iter().map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.as_str() }).collect();
            let mut cx = Cx { world: &world, generics: generic_names, stack: Vec::new() };
            if let Err(reason) = cx.boundary(&p.ty, Pos::Param) {
                bad(format!("`{}` functions cannot use `{}` here: {} (parameter `{}` of `{}`; Document 21 §9.12)", what, show(&p.ty), reason, p.name, name));
            }
        }
        if let Some(rt) = &f.return_type {
            let generic_names: Vec<&str> = f.generics.0.iter().map(|g| match g { GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name.as_str() }).collect();
            let mut cx = Cx { world: &world, generics: generic_names, stack: Vec::new() };
            if let Err(reason) = cx.boundary(rt, Pos::Return) {
                bad(format!("`{}` functions cannot use `{}` here: {} (return type of `{}`; Document 21 §9.12)", what, show(rt), reason, name));
            }
        }
        if f.is_export {
            if let Some(first) = seen.get(&name) {
                bad(format!("the export name `{}` is used twice: first at {}, again here; export names are the plain item names and must be unique in the package, also across modules (Document 21 §9.3)", name, first));
            } else {
                seen.insert(name.clone(), at.clone());
            }
        }
    }
    errors
}

struct World<'a> {
    structs: HashMap<&'a str, &'a StructDecl>,
    enums: HashMap<&'a str, &'a EnumDecl>,
}

#[derive(Clone, Copy, PartialEq)]
enum Pos {
    /// a parameter of the function itself (callbacks and `()` allowed)
    Param,
    /// the return type of the function itself (`Result` and `()` allowed)
    Return,
    /// anywhere inside another boundary type
    Inner,
}

struct Cx<'a> {
    world: &'a World<'a>,
    generics: Vec<&'a str>,
    /// the named types being expanded (to find a type that contains itself)
    stack: Vec<String>,
}

impl<'a> Cx<'a> {
    fn boundary(&mut self, t: &Type, pos: Pos) -> Result<(), String> {
        match t {
            Type::Primitive(n) => match n.as_str() {
                "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "f32" | "f64" | "bool" | "char" | "String" => Ok(()),
                "str" => Err("a string slice has no owner; use `String`".into()),
                other => Err(format!("`{}` is not a boundary type", other)),
            },
            Type::Unit => Ok(()),
            Type::Never => Err("the never type has no value".into()),
            Type::Ref { .. } => Err("references (`borrow`, `&`) cannot cross the boundary; pass the value itself".into()),
            Type::RawPtr { .. } => Err("raw pointers cannot cross the boundary".into()),
            Type::Dyn(..) => Err("`dyn` types cannot cross the boundary: function values of this kind arrive with Phase 16 (A2); use a `fn(A, …) -> R` value for a callback".into()),
            Type::Assoc(..) => Err("an associated type is not a concrete boundary type".into()),
            Type::ConstArg(_) => Err("a constant is not a type".into()),
            Type::Array(inner, _) => self.boundary(inner, Pos::Inner),
            Type::Tuple(ts) => {
                if ts.len() > 12 {
                    return Err(format!("tuples with more than 12 elements are not supported (this one has {})", ts.len()));
                }
                for x in ts {
                    self.boundary(x, Pos::Inner)?;
                }
                Ok(())
            }
            Type::Option(inner) => {
                if matches!(**inner, Type::Unit) {
                    return Err("`Option<()>`: the JavaScript side cannot tell them apart".into());
                }
                if matches!(**inner, Type::Option(_)) {
                    return Err("`Option<Option<T>>`: the JavaScript side cannot tell them apart".into());
                }
                self.boundary(inner, Pos::Inner)
            }
            Type::Result(ok, err) => {
                if pos != Pos::Return {
                    return Err("`Result` is only allowed as the return type of the function (a parameter or a field cannot be a `Result`)".into());
                }
                self.boundary(ok, Pos::Inner)?;
                if matches!(**err, Type::Unit) {
                    return Err("the error type of a `Result` must be a boundary type other than `()`".into());
                }
                self.boundary(err, Pos::Inner)
            }
            Type::Fn(args, ret) => {
                if pos != Pos::Param {
                    return Err("function values can only be parameters of the function itself".into());
                }
                for a in args {
                    self.boundary(a, Pos::Inner).map_err(|e| format!("in a callback argument: {}", e))?;
                }
                self.boundary(ret, Pos::Inner).map_err(|e| format!("in the callback result: {}", e))
            }
            Type::Named(name, args) => self.named(name, args, pos),
        }
    }

    fn named(&mut self, name: &str, args: &[Type], pos: Pos) -> Result<(), String> {
        let shown = demangle(name);
        if self.generics.contains(&name) {
            return Err(format!("`{}` is a type parameter; exported functions must be concrete", shown));
        }
        match name {
            "Box" if args.len() == 1 => return self.boundary(&args[0], pos),
            "Rc" | "Arc" | "Weak" => return Err(format!("`{}` is a reference-counted pointer and has no JavaScript equivalent", shown)),
            "Vec" | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet" => {
                return Err(format!("`{}` needs `std::collections`, which arrives in Phase 16 (collections across the boundary: Document 21 §9.12 item 9)", shown))
            }
            "Future" | "Generator" | "JoinHandle" | "ActorRef" | "Atomic" | "Mutex" | "RwLock" | "Spinlock" | "Sender" | "Receiver" => {
                return Err(format!("`{}` is a runtime object and cannot cross the boundary", shown))
            }
            _ => {}
        }
        if let Some(s) = self.world.structs.get(name).copied() {
            if self.stack.iter().any(|n| n == name) {
                let mut cycle = self.stack.iter().skip_while(|n| *n != name).map(|n| demangle(n)).collect::<Vec<_>>();
                cycle.push(shown.clone());
                return Err(format!("`{}` contains itself ({}), so it has no finite JavaScript shape", shown, cycle.join(" -> ")));
            }
            self.stack.push(name.to_string());
            let subst = bindings(&s.generics, args);
            let r = self.struct_fields(s, &shown, &subst);
            self.stack.pop();
            return r;
        }
        if let Some(e) = self.world.enums.get(name).copied() {
            if self.stack.iter().any(|n| n == name) {
                let mut cycle = self.stack.iter().skip_while(|n| *n != name).map(|n| demangle(n)).collect::<Vec<_>>();
                cycle.push(shown.clone());
                return Err(format!("`{}` contains itself ({}), so it has no finite JavaScript shape", shown, cycle.join(" -> ")));
            }
            self.stack.push(name.to_string());
            let subst = bindings(&e.generics, args);
            let mut r = Ok(());
            'v: for v in &e.variants {
                for d in &v.data {
                    let d = apply(d, &subst);
                    if let Err(x) = self.boundary(&d, Pos::Inner) {
                        r = Err(format!("variant `{}` of `{}` has a payload that cannot cross: {}", v.name, shown, x));
                        break 'v;
                    }
                }
            }
            self.stack.pop();
            return r;
        }
        Err(format!("`{}` is not a boundary type (numbers, `bool`, `char`, `String`, arrays, tuples, `Option`, `Result` as a return type, structs, enums and callbacks are)", shown))
    }

    fn struct_fields(&mut self, s: &StructDecl, shown: &str, subst: &HashMap<String, Type>) -> Result<(), String> {
        match &s.body {
            StructBody::Named(fields) => {
                for f in fields {
                    if f.visibility == Visibility::Private {
                        return Err(format!("exported type `{}` has a private field `{}`; make the struct and every field `pub`", shown.rsplit("::").next().unwrap_or(shown), f.name));
                    }
                    let ty = apply(&f.ty, subst);
                    self.boundary(&ty, Pos::Inner).map_err(|e| format!("field `{}` of `{}`: {}", f.name, shown, e))?;
                }
                Ok(())
            }
            StructBody::Tuple(tys) => {
                for (i, t) in tys.iter().enumerate() {
                    if s.tuple_vis.get(i).copied().unwrap_or(Visibility::Private) == Visibility::Private {
                        return Err(format!("exported type `{}` has a private field `{}`; make every field `pub`", shown.rsplit("::").next().unwrap_or(shown), i));
                    }
                    let ty = apply(t, subst);
                    self.boundary(&ty, Pos::Inner).map_err(|e| format!("field {} of `{}`: {}", i, shown, e))?;
                }
                Ok(())
            }
            StructBody::Unit => Ok(()),
        }
    }
}

fn bindings(g: &GenericParams, args: &[Type]) -> HashMap<String, Type> {
    let mut m = HashMap::new();
    for (p, a) in g.0.iter().zip(args.iter()) {
        if let GenericParam::Type { name, .. } = p {
            m.insert(name.clone(), a.clone());
        }
    }
    m
}

fn apply(t: &Type, m: &HashMap<String, Type>) -> Type {
    if m.is_empty() {
        return t.clone();
    }
    match t {
        Type::Named(n, a) if a.is_empty() && m.contains_key(n) => m[n].clone(),
        Type::Named(n, a) => Type::Named(n.clone(), a.iter().map(|x| apply(x, m)).collect()),
        Type::Array(i, n) => Type::Array(Box::new(apply(i, m)), n.clone()),
        Type::Tuple(v) => Type::Tuple(v.iter().map(|x| apply(x, m)).collect()),
        Type::Option(i) => Type::Option(Box::new(apply(i, m))),
        Type::Result(a, b) => Type::Result(Box::new(apply(a, m)), Box::new(apply(b, m))),
        Type::Fn(a, r) => Type::Fn(a.iter().map(|x| apply(x, m)).collect(), Box::new(apply(r, m))),
        Type::Ref { lifetime, mutable, inner } => Type::Ref { lifetime: lifetime.clone(), mutable: *mutable, inner: Box::new(apply(inner, m)) },
        Type::RawPtr { mutable, inner } => Type::RawPtr { mutable: *mutable, inner: Box::new(apply(inner, m)) },
        other => other.clone(),
    }
}

/// A type as the user wrote it, for messages.
pub fn show(t: &Type) -> String {
    match t {
        Type::Primitive(n) => n.clone(),
        Type::Named(n, a) if a.is_empty() => demangle(n),
        Type::Named(n, a) => format!("{}<{}>", demangle(n), a.iter().map(show).collect::<Vec<_>>().join(", ")),
        Type::Assoc(b, n) => format!("{}::{}", show(b), n),
        Type::Array(i, None) => format!("[{}]", show(i)),
        Type::Array(i, Some(_)) => format!("[{}; N]", show(i)),
        Type::Tuple(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(", ")),
        Type::Ref { mutable, inner, .. } => format!("&{}{}", if *mutable { "mut " } else { "" }, show(inner)),
        Type::RawPtr { mutable, inner } => format!("*{} {}", if *mutable { "mut" } else { "const" }, show(inner)),
        Type::Dyn(n, a, _) => if a.is_empty() { format!("dyn {}", n) } else { format!("dyn {}<{}>", n, a.iter().map(show).collect::<Vec<_>>().join(", ")) },
        Type::Fn(a, r) => format!("fn({}) -> {}", a.iter().map(show).collect::<Vec<_>>().join(", "), show(r)),
        Type::Option(i) => format!("Option<{}>", show(i)),
        Type::Result(a, b) => format!("Result<{}, {}>", show(a), show(b)),
        Type::Unit => "()".into(),
        Type::Never => "!".into(),
        Type::ConstArg(_) => "<const>".into(),
    }
}
