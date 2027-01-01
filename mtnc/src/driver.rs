//! The compilation pipeline (Document 17 §1): lex -> parse -> type check
//! (incl. exhaustiveness) -> borrow check -> [desugar `try`/`catch`] -> LLVM
//! IR -> native executable. Used by the CLI and by the tests.

use crate::ast::Program;
use crate::borrow::BorrowChecker;
use crate::codegen::{Codegen, Options};
use crate::desugar;
use crate::lexer;
use crate::parser::parse_program;
pub use crate::target::Target;
use crate::types::TypeChecker;
use inkwell::context::Context;
use inkwell::targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target as LlvmTarget, TargetMachine};
use inkwell::OptimizationLevel;
use std::path::Path;
use std::process::Command;

/// The C runtime for tasks and threads (Phase 12 M3), embedded in the compiler.
const RUNTIME_C: &str = include_str!("../runtime/mtn_rt.c");

/// A program that passed every front-end check.
pub struct Checked {
    pub program: Program,
    pub tc: TypeChecker,
}

/// `mtnc check`: lexer, parser, type checker (incl. exhaustiveness), borrow
/// checker. Returns every diagnostic found, never stops at the first stage's
/// first error within a stage; later stages run only if earlier ones are clean
/// (their results would be meaningless on a broken tree).
/// The compiler-known `Allocator` trait (Document 13 §3.2). It needs no declaration in user code
/// (`impl Allocator for ArenaAllocator` is written without one), so it is added to every program
/// unless the program declares its own trait of that name.
const PRELUDE: &str = "trait Allocator {\n    fn alloc(borrow mut self, size: usize, align: usize) -> *mut u8;\n    fn dealloc(borrow mut self, ptr: *mut u8, size: usize);\n}\n";

/// The temporary runtime leaf futures (Document 12 §11.4), written as ordinary `async fn`s over two
/// compiler-known suspension primitives; added only to programs that mention them.
const ASYNC_PRELUDE: &str = "async fn yieldNow() {\n    __await_yield();\n}\nasync fn sleepMs(ms: u64) {\n    __await_sleep(ms);\n}\n";

fn inject_async_prelude(program: &mut crate::ast::Program) {
    use crate::ast::ItemKind;
    if program.items.iter().any(|i| matches!(&i.kind, ItemKind::Fn(f) if f.name == "yieldNow" || f.name == "sleepMs")) {
        return;
    }
    let (tokens, _) = lexer::tokenize(ASYNC_PRELUDE);
    let (prelude, errs) = parse_program(tokens);
    assert!(errs.is_empty(), "internal: the async prelude does not parse");
    let mut items = prelude.items;
    items.append(&mut program.items);
    program.items = items;
}

/// The compiler-known `Drop` trait (Document 6 §9.9). Always added; a user trait of that name is
/// rejected by `dropcheck` before this runs.
const DROP_PRELUDE: &str = "trait Drop {\n    fn drop(borrow mut self);\n}\n";

/// Document 14 §9.4: the memory orderings of `Atomic<T>`. Skipped when the program declares its own `Ordering`.
const ORDERING_PRELUDE: &str = "enum Ordering {\n    Relaxed,\n    Acquire,\n    Release,\n    AcqRel,\n    SeqCst,\n}\n";

fn inject_prelude(program: &mut crate::ast::Program) {
    use crate::ast::ItemKind;
    let has_allocator = program.items.iter().any(|i| matches!(&i.kind, ItemKind::Trait(t) if t.name == "Allocator"));
    let declares_ordering = program.items.iter().any(|i| match &i.kind {
        ItemKind::Struct(d) => d.name == "Ordering",
        ItemKind::Enum(d) => d.name == "Ordering",
        ItemKind::Trait(d) => d.name == "Ordering",
        ItemKind::Fn(d) => d.name == "Ordering",
        _ => false,
    });
    let ordering = if declares_ordering { "" } else { ORDERING_PRELUDE };
    let src = if has_allocator { format!("{}{}", DROP_PRELUDE, ordering) } else { format!("{}{}{}", PRELUDE, DROP_PRELUDE, ordering) };
    let (tokens, _) = lexer::tokenize(&src);
    let (prelude, errs) = parse_program(tokens);
    assert!(errs.is_empty(), "internal: the prelude does not parse");
    let mut items = prelude.items;
    items.append(&mut program.items);
    program.items = items;
}

/// A parsed and name-resolved program: one flat `Program` (Document 17 §10.12) plus what is needed to
/// demangle and locate diagnostics.
pub struct Unit {
    pub program: Program,
    pub wants_async: bool,
    pub info: crate::resolve::ResolveInfo,
    /// every package of the graph with the number of `.mtn` files read from it, keyed by its canonical directory
    /// (so a caller that checks several units can count a shared package once)
    pub package_files: Vec<(std::path::PathBuf, usize)>,
    /// the `--target` the unit was loaded for (`wasm`: `thread::spawnOS` is rejected by the type check)
    pub target: Target,
}

fn lex_and_parse(src: &str, file: Option<&str>, target: Target, dropped: &mut std::collections::BTreeMap<String, String>) -> Result<(Program, bool), Vec<String>> {
    let (tokens, lex_errs) = lexer::tokenize(src);
    let at = |e: String| -> String {
        match file {
            Some(f) => e.replacen(" --> ", &format!(" --> {}:", f), 1),
            None => e,
        }
    };
    if !lex_errs.is_empty() {
        return Err(lex_errs.iter().map(|d| at(d.to_string())).collect());
    }
    let wants_async = tokens.iter().any(|t| matches!(&t.kind, crate::token::TokenKind::Ident(n) if n == "yieldNow" || n == "sleepMs"));
    let (mut program, parse_errs) = parse_program(tokens);
    if !parse_errs.is_empty() {
        return Err(parse_errs.iter().map(|e| at(format!("error: {} --> {}", e.message, e.span))).collect());
    }
    // Document 21 §9.2, §9.14: `#target` blocks of the other target are dropped, those of this target are spliced in,
    // before name resolution
    let mut target_errs = Vec::new();
    program.items = crate::target::filter_items(std::mem::take(&mut program.items), target, &mut target_errs, dropped);
    if !target_errs.is_empty() {
        return Err(target_errs.into_iter().map(at).collect());
    }
    Ok((program, wants_async))
}

/// A loose `.mtn` file: a package with one root module.
pub fn load_single(src: &str) -> Result<Unit, Vec<String>> {
    load_single_for(src, Target::Native)
}

/// Like `load_single` for the given `--target`.
pub fn load_single_for(src: &str, target: Target) -> Result<Unit, Vec<String>> {
    let mut dropped = std::collections::BTreeMap::new();
    let (program, wants_async) = lex_and_parse(src, None, target, &mut dropped)?;
    let mut r = crate::resolve::resolve_single(program, "")?;
    r.info.dropped = dropped;
    let rule_errors = crate::wasmrules::check(&r.program, &r.info);
    if !rule_errors.is_empty() {
        return Err(rule_errors);
    }
    Ok(Unit { program: r.program, wants_async, info: r.info, package_files: Vec::new(), target })
}

/// The package in `root` and all its dependencies (Document 15 §8.6, §8.11): every module of every package is
/// parsed, then one name-resolution pass builds the flat program. All errors of all files are returned together.
/// `locked` is `--locked`: `mountain.lock` must be current (it is written when missing or stale otherwise).
pub fn load_project_unit(root: &std::path::Path, locked: bool) -> Result<(Unit, crate::project::ProjectPackage), Vec<String>> {
    load_project_unit_for(root, locked, Target::Native)
}

/// Like `load_project_unit` for the given `--target`.
pub fn load_project_unit_for(root: &std::path::Path, locked: bool, target: Target) -> Result<(Unit, crate::project::ProjectPackage), Vec<String>> {
    use crate::package::PackageKind;
    let project = crate::project::load_project(root, locked)?;
    crate::project::sync_lock(&project, root, locked)?;
    let mut errors = Vec::new();
    let mut wants_async = false;
    let mut dropped_all = std::collections::BTreeMap::new();
    let mut units: Vec<crate::resolve::PackageUnit> = Vec::new();
    for (k, pp) in project.packages.iter().enumerate() {
        let pkg = &pp.pkg;
        let label = |f: &str| -> String {
            if k == 0 {
                f.to_string()
            } else {
                format!("package `{}` ({}) {}", pkg.manifest.name, pp.rel, f)
            }
        };
        let mut files: Vec<(Vec<String>, Option<String>)> = vec![(Vec::new(), Some(pkg.root_file.clone()))];
        for m in &pkg.modules {
            files.push((m.path.clone(), m.file.clone()));
        }
        let mut sources = Vec::new();
        for (path, file) in files {
            let items = match &file {
                None => Vec::new(),
                Some(f) => {
                    let full = pkg.root.join(f);
                    let shown = label(f);
                    match std::fs::read_to_string(&full) {
                        Err(e) => {
                            errors.push(format!("error: could not read {}: {}", shown, e));
                            continue;
                        }
                        Ok(src) => match lex_and_parse(&src, Some(&shown), target, &mut dropped_all) {
                            Ok((p, wa)) => {
                                wants_async |= wa;
                                p.items
                            }
                            Err(mut e) => {
                                errors.append(&mut e);
                                continue;
                            }
                        },
                    }
                }
            };
            sources.push(crate::resolve::ModuleSource { path, file: file.map(|f| label(&f)), items });
        }
        units.push(crate::resolve::PackageUnit {
            name: pkg.manifest.name.clone(),
            ident: pkg.manifest.name.replace('-', "_"),
            display: pp.rel.clone(),
            sources,
            deps: pp.deps.clone(),
        });
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut r = crate::resolve::resolve_packages(units, false)?;
    r.info.dropped = dropped_all;
    let rule_errors = crate::wasmrules::check(&r.program, &r.info);
    if !rule_errors.is_empty() {
        return Err(rule_errors);
    }
    let root_pkg = &project.packages[0];
    // a binary package needs `fn main` in its root module
    if root_pkg.pkg.kind == PackageKind::Binary {
        let has_main = r.program.items.iter().any(|i| matches!(&i.kind, crate::ast::ItemKind::Fn(f) if f.name == "main"));
        if !has_main {
            return Err(vec![format!("error: the binary package `{}` has no `fn main` in {} (a binary package starts at `fn main` of its root module; Document 15 §8.2)", root_pkg.pkg.manifest.name, root_pkg.pkg.root_file)]);
        }
    }
    let package_files: Vec<(std::path::PathBuf, usize)> = project
        .packages
        .iter()
        .map(|p| (std::fs::canonicalize(&p.pkg.root).unwrap_or_else(|_| p.pkg.root.clone()), 1 + p.pkg.modules.iter().filter(|m| m.file.is_some()).count()))
        .collect();
    Ok((Unit { program: r.program, wants_async, info: r.info, package_files, target }, root_pkg.clone()))
}

pub fn check_source(src: &str) -> Result<Checked, Vec<String>> {
    check_unit(load_single(src)?)
}

/// `check_source` for the given `--target` (`mtnc check --target wasm`).
pub fn check_source_for(src: &str, target: Target) -> Result<Checked, Vec<String>> {
    check_unit(load_single_for(src, target)?)
}

/// Type and borrow checks of a resolved unit. Every diagnostic is demangled; for a package it also names
/// the file and the module path.
pub fn check_unit(unit: Unit) -> Result<Checked, Vec<String>> {
    let info = unit.info.clone();
    check_parsed(unit.program, unit.wants_async, &unit.info, unit.target).map_err(|es| es.iter().map(|e| info.annotate(e)).collect())
}

fn check_parsed(mut program: Program, wants_async_leaves: bool, info: &crate::resolve::ResolveInfo, target: Target) -> Result<Checked, Vec<String>> {
    let drop_errors = crate::dropcheck::check(&program);
    if !drop_errors.is_empty() {
        return Err(drop_errors);
    }
    inject_prelude(&mut program);
    if wants_async_leaves {
        inject_async_prelude(&mut program);
    }
    desugar::desugar_join(&mut program);
    desugar::desugar_tuple_ctors(&mut program);
    let actor_errors = desugar::desugar_actors(&mut program);
    if !actor_errors.is_empty() {
        return Err(actor_errors);
    }
    // Same-named nested items of different functions get distinct names first.
    crate::scope::scope_nested_items(&mut program);
    desugar::inline_generic_default_methods(&mut program);
    let mut tc = TypeChecker::new();
    tc.no_os_threads = target == Target::Wasm;
    tc.check_program(&program);
    let mut errors: Vec<String> = tc.errors.iter().map(|e| e.to_string()).collect();
    // Document 15 §8.5: field and method visibility needs the receiver types, so it runs right here
    errors.extend(crate::visibility::check_members(&program, &tc, info));
    let mut bc = BorrowChecker::new();
    bc.set_owning_exprs(tc.owning_expr_addrs());
    bc.set_fn_exprs(tc.fn_expr_addrs());
    bc.set_join_receivers(tc.join_receiver_addrs());
    bc.set_guard_exprs(tc.guard_expr_addrs());
    bc.set_tuple_copy(tc.tuple_copy_map());
    bc.check_program(&program);
    errors.extend(bc.errors.iter().map(|e| e.to_string()));
    if errors.is_empty() {
        // Phase 11b-2: monomorphize to a fixpoint (Document 17 §5), then
        // re-check the concrete program; the borrow checker also sees the
        // specialized copies.
        let mut made = std::collections::HashSet::new();
        let mut depth = 0usize;
        let mut changed_any = false;
        loop {
            if !crate::mono::round(&mut program, &tc, &mut made)? {
                break;
            }
            changed_any = true;
            depth += 1;
            if depth > crate::mono::MAX_DEPTH {
                return Err(vec![format!("error: generic instantiation nests deeper than {} levels -- a generic function seems to instantiate itself infinitely (Document 8)", crate::mono::MAX_DEPTH)]);
            }
            // Errors between rounds can be transient (a literal still named by the
            // generic template); only the final check below reports them.
            tc = TypeChecker::new();
            tc.no_os_threads = target == Target::Wasm;
            tc.check_program(&program);
        }
        let has_generic_fn = program.items.iter().any(|it| match &it.kind {
            crate::ast::ItemKind::Fn(f) => !f.generics.0.is_empty(),
            crate::ast::ItemKind::Struct(s) => !s.generics.0.is_empty(),
            crate::ast::ItemKind::Enum(e) => !e.generics.0.is_empty(),
            crate::ast::ItemKind::Impl(i) => !i.generics.0.is_empty() || !i.target.args.is_empty(),
            _ => false,
        });
        if changed_any || has_generic_fn {
            crate::mono::strip_generics(&mut program);
            tc = TypeChecker::new();
            tc.no_os_threads = target == Target::Wasm;
            tc.final_pass = true;
            tc.check_program(&program);
            let mut e2: Vec<String> = tc.errors.iter().map(|e| e.to_string()).collect();
            let mut bc2 = BorrowChecker::new();
            bc2.set_owning_exprs(tc.owning_expr_addrs());
            bc2.set_fn_exprs(tc.fn_expr_addrs());
            bc2.set_join_receivers(tc.join_receiver_addrs());
    bc2.set_guard_exprs(tc.guard_expr_addrs());
    bc2.set_tuple_copy(tc.tuple_copy_map());
            bc2.check_program(&program);
            e2.extend(bc2.errors.iter().map(|e| e.to_string()));
            if !e2.is_empty() {
                return Err(e2);
            }
        }
        let moves = crate::dropmoves::check(&program, &tc);
        if !moves.is_empty() {
            return Err(moves);
        }
        Ok(Checked { program, tc })
    } else {
        Err(errors)
    }
}

const WASM_TRIPLE: &str = "wasm32-unknown-unknown";

fn machine_for(release: bool, target: Target) -> Result<TargetMachine, String> {
    if target == Target::Wasm {
        LlvmTarget::initialize_webassembly(&InitializationConfig::default());
        let triple = inkwell::targets::TargetTriple::create(WASM_TRIPLE);
        let t = LlvmTarget::from_triple(&triple).map_err(|e| e.to_string())?;
        return t
            .create_target_machine(&triple, "generic", "", if release { OptimizationLevel::Aggressive } else { OptimizationLevel::None }, RelocMode::Static, CodeModel::Default)
            .ok_or_else(|| "could not create an LLVM target machine for wasm32 (this LLVM build has no WebAssembly backend)".to_string());
    }
    LlvmTarget::initialize_native(&InitializationConfig::default())?;
    let triple = TargetMachine::get_default_triple();
    let target = LlvmTarget::from_triple(&triple).map_err(|e| e.to_string())?;
    target
        .create_target_machine(
            &triple,
            "generic",
            "",
            if release { OptimizationLevel::Aggressive } else { OptimizationLevel::None },
            RelocMode::PIC,
            CodeModel::Default,
        )
        .ok_or_else(|| "could not create an LLVM target machine for this host".to_string())
}

fn recheck(program: &Program, what: &str) -> Result<TypeChecker, Vec<String>> {
    let mut tc2 = TypeChecker::new();
    tc2.check_program(program);
    if !tc2.errors.is_empty() {
        let mut e = vec![format!("internal error: the program failed to type-check after {}", what)];
        e.extend(tc2.errors.iter().map(|x| x.to_string()));
        return Err(e);
    }
    Ok(tc2)
}

/// Front end + desugaring + IR generation, then `f` is given the finished
/// (verified) module. Everything LLVM-related lives inside this call.
fn with_module<T>(unit: Unit, opts: &Options, f: impl FnOnce(&inkwell::module::Module, &TargetMachine) -> Result<T, Vec<String>>) -> Result<T, Vec<String>> {
    with_module_for(unit, opts, Target::Native, f)
}

fn with_module_for<T>(unit: Unit, opts: &Options, target: Target, f: impl FnOnce(&inkwell::module::Module, &TargetMachine) -> Result<T, Vec<String>>) -> Result<T, Vec<String>> {
    with_module_iface(unit, opts, target, |m, tm, _| f(m, tm))
}

/// Like `with_module_for`; `f` also gets the exports of the module (what the wasm glue needs).
fn with_module_iface<T>(unit: Unit, opts: &Options, target: Target, f: impl FnOnce(&inkwell::module::Module, &TargetMachine, &crate::codegen::WasmInterface) -> Result<T, Vec<String>>) -> Result<T, Vec<String>> {
    // later stages talk about mangled names too (and may name something that exists only under the other target)
    let info = unit.info.clone();
    with_module_inner(unit, opts, target, f).map_err(|es| es.iter().map(|e| info.annotate(e)).collect())
}

fn with_module_inner<T>(unit: Unit, opts: &Options, target: Target, f: impl FnOnce(&inkwell::module::Module, &TargetMachine, &crate::codegen::WasmInterface) -> Result<T, Vec<String>>) -> Result<T, Vec<String>> {
    let Checked { mut program, tc } = check_unit(unit)?;
    let mut tc = tc;
    // Lowering passes that rewrite the AST; after each, the program is checked
    // again (the synthesized code is ordinary source, and the typed table is
    // keyed by node address, so it must be rebuilt for the new tree).
    if desugar::inline_default_methods(&mut program) {
        tc = recheck(&program, "inlining trait default methods")?;
    }
    if desugar::contains_try(&program) {
        desugar::desugar_try(&mut program, &tc)?;
        tc = recheck(&program, "desugaring `try`/`catch`")?;
    }
    let tm = machine_for(opts.release, target).map_err(|e| vec![e])?;
    let context = Context::create();
    let mut cg = Codegen::new(&context, "mountain", tm.get_target_data(), &tc.expr_types, &tc.impl_choice, opts.clone());
    // the triple is set before generation: codegen names the entry point after it (`__mtn_main` on wasm32)
    cg.module.set_triple(&tm.get_triple());
    cg.module.set_data_layout(&tm.get_target_data().get_data_layout());
    cg.set_by_ref_matches(tc.match_by_ref.clone());
    cg.set_dyn_coercions(tc.dyn_coercions.clone());
    // capture analysis of the final program (the AST was rewritten, so it is recomputed)
    let mut cbc = BorrowChecker::new();
    cbc.set_owning_exprs(tc.owning_expr_addrs());
    cbc.set_fn_exprs(tc.fn_expr_addrs());
    cbc.set_join_receivers(tc.join_receiver_addrs());
    cbc.set_guard_exprs(tc.guard_expr_addrs());
    cbc.set_tuple_copy(tc.tuple_copy_map());
    cbc.check_program(&program);
    cg.set_closure_infos(cbc.closure_info.clone());
    cg.generate(&program)?;
    cg.module.verify().map_err(|e| vec![format!("internal error: LLVM rejected the generated IR: {}", e.to_string())])?;
    let iface = cg.wasm_interface();
    f(&cg.module, &tm, &iface)
}

fn has_coroutines(m: &inkwell::module::Module) -> bool {
    let kind = inkwell::attributes::Attribute::get_named_enum_kind_id("presplitcoroutine");
    m.get_functions().any(|f| f.get_enum_attribute(inkwell::attributes::AttributeLoc::Function, kind).is_some())
}

/// The textual LLVM IR of `src` (used by tests and `mtnc build --emit-ir`).
pub fn emit_ir(src: &str, opts: &Options) -> Result<String, Vec<String>> {
    emit_ir_unit(load_single(src)?, opts)
}

pub fn emit_ir_unit(unit: Unit, opts: &Options) -> Result<String, Vec<String>> {
    with_module(unit, opts, |m, _| Ok(m.print_to_string().to_string()))
}

/// The LLVM IR of a build for `target` (`mtnc build --emit-ir --target wasm`, Document 21 §9.1).
pub fn emit_ir_unit_for(unit: Unit, opts: &Options, target: Target) -> Result<String, Vec<String>> {
    with_module_for(unit, opts, target, |m, _| Ok(m.print_to_string().to_string()))
}

/// Compiles `src` to a native executable at `out` (object file + system `cc`).
/// No file is written unless every stage succeeds.
pub fn build_executable(src: &str, out: &Path, opts: &Options) -> Result<(), Vec<String>> {
    build_executable_unit(load_single(src)?, out, opts)
}

pub fn build_executable_unit(unit: Unit, out: &Path, opts: &Options) -> Result<(), Vec<String>> {
    let obj = out.with_extension("o");
    let uses_rt = with_module(unit, opts, |m, tm| {
        // tasks/threads start the runtime (`__mtn_rt_init`); locks alone only need its lock section linked in
        let uses_rt = m.get_function("__mtn_rt_init").is_some() || m.get_functions().any(|f| f.get_name().to_string_lossy().starts_with("__mtn_lock_") || f.get_name().to_string_lossy().starts_with("__mtn_chan_"));
        // generators are LLVM coroutines: the coroutine passes must run even without optimization
        let pipeline = if opts.release { Some("default<O2>") } else if has_coroutines(m) { Some("default<O0>") } else { None };
        if let Some(p) = pipeline {
            m.run_passes(p, tm, inkwell::passes::PassBuilderOptions::create())
                .map_err(|e| vec![format!("internal error: LLVM optimization failed: {}", e.to_string())])?;
        }
        tm.write_to_file(m, FileType::Object, &obj).map_err(|e| vec![format!("could not write the object file: {}", e.to_string())])?;
        Ok(uses_rt)
    })?;
    // Linking: system C compiler driver, no LTO (see PROGRESS.md). A program that uses tasks or
    // threads also gets the C runtime (Phase 12 M3), compiled here into a private temp dir; other
    // programs link exactly as before (no runtime, no `-pthread`).
    let mut rt_dir = None;
    let mut cmd = Command::new("cc");
    cmd.arg(&obj);
    if uses_rt {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("mtnc-rt-{}-{}", std::process::id(), COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join("mtn_rt.c"), RUNTIME_C)) {
            let _ = std::fs::remove_file(&obj);
            return Err(vec![format!("could not write the runtime sources: {}", e)]);
        }
        cmd.arg(dir.join("mtn_rt.c")).args(["-O2", "-pthread", "-Wall", "-Wextra", "-Werror"]);
        rt_dir = Some(dir);
    }
    let status = cmd.arg("-o").arg(out).arg("-lm").status(); // libm: float `**` and `%` call `pow`/`fmod`
    if let Some(d) = rt_dir {
        let _ = std::fs::remove_dir_all(d);
    }
    let _ = std::fs::remove_file(&obj);
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(vec![format!("linking failed (`cc` exited with {})", s)]),
        Err(e) => Err(vec![format!("could not run the system linker `cc`: {}", e)]),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// WebAssembly (Document 21 §9.1, §9.4)
// ---------------------------------------------------------------------------------------------------------------

/// The freestanding runtime of the wasm target (the counterpart of `RUNTIME_C`).
const RUNTIME_WASM_C: &str = include_str!("../runtime/mtn_rt_wasm.c");

/// The first of `names` that runs (`--version`), as the name to execute.
pub fn find_tool(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find(|n| Command::new(n).arg("--version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false))
        .map(|s| s.to_string())
}

pub fn find_clang() -> Option<String> {
    find_tool(&["clang-18", "clang"])
}

pub fn find_wasm_ld() -> Option<String> {
    find_tool(&["wasm-ld-18", "wasm-ld"])
}

/// The message for a missing tool of the wasm build (Document 21 §9.1).
pub fn missing_tool_message(what: &str) -> String {
    match what {
        "clang" => "`--target wasm` needs `clang` (tried `clang-18` and `clang`) to link the module, and it is not installed; install it with `apt install clang-18 lld-18`".to_string(),
        "wasm-ld" => "`--target wasm` needs `wasm-ld` (tried `wasm-ld-18` and `wasm-ld`) to link the module, and it is not installed; install it with `apt install clang-18 lld-18`".to_string(),
        _ => format!("`{}` is needed here and is not installed", what),
    }
}

/// The output directory must be usable (checked before the slow compilation): the nearest existing ancestor of `dir`
/// (or `dir` itself) has to be a directory, never a file.
pub fn check_out_dir(dir: &Path) -> Result<(), String> {
    let mut cur: Option<&Path> = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            return Ok(());
        }
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(if p == dir {
                    format!("the output path {} exists and is a file, not a directory; `-o` names the directory that receives the module", dir.display())
                } else {
                    format!("cannot create the output directory {}: {} is a file, not a directory", dir.display(), p.display())
                })
            }
            Err(_) => cur = p.parent(),
        }
    }
    Ok(())
}

/// Creates `dir` (and its missing parents) and returns the directories that were created, outermost first.
fn create_out_dir(dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut missing: Vec<std::path::PathBuf> = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.exists() {
            break;
        }
        missing.push(p.to_path_buf());
        cur = p.parent();
    }
    missing.reverse();
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create the output directory {}: {}", dir.display(), e))?;
    Ok(missing)
}

/// Compiles `unit` for wasm32 and writes `<dir>/<name>.wasm`, `<name>.js`, `<name>.d.ts` and `package.json`.
/// Everything is built in a temporary directory first and copied into `dir` at the very end: a build that fails leaves
/// nothing behind in (or of) `dir`.
pub fn build_wasm_unit(unit: Unit, dir: &Path, name: &str, opts: &Options) -> Result<(), Vec<String>> {
    let clang = find_clang().ok_or_else(|| vec![missing_tool_message("clang")])?;
    let wasm_ld = find_wasm_ld().ok_or_else(|| vec![missing_tool_message("wasm-ld")])?;
    check_out_dir(dir).map_err(|e| vec![e])?;
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let tmp = std::env::temp_dir().join(format!("mtnc-wasm-{}-{}", std::process::id(), COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
    std::fs::create_dir_all(&tmp).map_err(|e| vec![format!("could not create a temporary directory: {}", e)])?;
    let result = build_wasm_in(unit, name, opts, &clang, &wasm_ld, &tmp).and_then(|()| publish_wasm(&tmp, dir, name));
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// Copies the four finished files from the staging directory into the output directory.
fn publish_wasm(tmp: &Path, dir: &Path, name: &str) -> Result<(), Vec<String>> {
    let files = [format!("{}.wasm", name), format!("{}.js", name), format!("{}.d.ts", name), "package.json".to_string()];
    let created = create_out_dir(dir).map_err(|e| vec![e])?;
    let mut done: Vec<std::path::PathBuf> = Vec::new();
    for f in &files {
        let to = dir.join(f);
        // copied under a private name and renamed: a build running at the same time in the same directory never
        // sees (or leaves) a half-written file
        let part = dir.join(format!(".{}.part{}", f, std::process::id()));
        let r = std::fs::copy(tmp.join(f), &part).and_then(|_| std::fs::rename(&part, &to));
        if let Err(e) = r {
            let _ = std::fs::remove_file(&part);
            for d in &done {
                let _ = std::fs::remove_file(d);
            }
            for c in created.iter().rev() {
                let _ = std::fs::remove_dir(c);
            }
            return Err(vec![format!("could not write {}: {}", to.display(), e)]);
        }
        done.push(to);
    }
    Ok(())
}

/// The wasm runtime has tasks, channels, locks, actors and async support (milestone M6). Only OS threads do not exist:
/// `thread::spawnOS` is a compile error here (Document 21 §9.9 rule 5).
fn wasm_runtime_gate(m: &inkwell::module::Module) -> Option<String> {
    let mut f = m.get_first_function();
    while let Some(func) = f {
        if func.count_basic_blocks() == 0 && func.get_name().to_string_lossy() == "__mtn_rt_spawn_os" {
            return Some("`thread::spawnOS` needs OS threads, which the wasm target does not have (planned with `--threads`, Phase 22)".to_string());
        }
        f = func.get_next_function();
    }
    None
}

fn build_wasm_in(unit: Unit, name: &str, opts: &Options, clang: &str, wasm_ld: &str, tmp: &Path) -> Result<(), Vec<String>> {
    let obj = tmp.join("program.o");
    let iface = with_module_iface(unit, opts, Target::Wasm, |m, tm, iface| {
        if let Some(msg) = wasm_runtime_gate(m) {
            return Err(vec![msg]);
        }
        let pipeline = if opts.release { Some("default<O2>") } else if has_coroutines(m) { Some("default<O0>") } else { None };
        if let Some(p) = pipeline {
            m.run_passes(p, tm, inkwell::passes::PassBuilderOptions::create()).map_err(|e| vec![format!("internal error: LLVM optimization failed: {}", e.to_string())])?;
        }
        tm.write_to_file(m, FileType::Object, &obj).map_err(|e| vec![format!("could not write the object file: {}", e.to_string())])?;
        Ok(iface.clone())
    })?;
    let rt = tmp.join("mtn_rt_wasm.c");
    std::fs::write(&rt, RUNTIME_WASM_C).map_err(|e| vec![format!("could not write the runtime sources: {}", e)])?;
    let rt_obj = tmp.join("mtn_rt_wasm.o");
    // the runtime is compiled by clang (freestanding, no builtins: `memcpy` & co. must not turn into calls to themselves)
    let cc = Command::new(clang)
        .args(["--target=wasm32-unknown-unknown", "-c", "-nostdlib", "-ffreestanding", "-fno-builtin", "-O2", "-Wall", "-Wextra", "-Werror"])
        // a library (no `main`) has no `_start` export: it is not one of the documented extra exports (Doc 21 §9.6)
        .args(if iface.has_main { &[][..] } else { &["-DMTN_NO_START"][..] })
        // `async` across the boundary: the host imports `armTimer`/`settle` and the exports `__mtn_resolve`/`__mtn_reject`
        .args(if iface.uses_async { &["-DMTN_ASYNC"][..] } else { &[][..] })
        .arg(&rt)
        .arg("-o")
        .arg(&rt_obj)
        .output();
    match cc {
        Ok(o) if o.status.success() => {}
        Ok(o) => return Err(vec![format!("internal error: compiling the wasm runtime failed (`{}` exited with {}):\n{}", clang, o.status, String::from_utf8_lossy(&o.stderr).trim_end())]),
        Err(e) => return Err(vec![format!("could not run `{}`: {}", clang, e)]),
    }
    let wasm = tmp.join(format!("{}.wasm", name));
    let ld = Command::new(wasm_ld)
        .arg(&obj)
        .arg(&rt_obj)
        .arg("-o")
        .arg(&wasm)
        .args(["--no-entry", "--stack-first", "--export=__stack_pointer", "-z", "stack-size=10485760", "--initial-memory=12582912"])
        .args(if iface.has_main { &["--export=_start"][..] } else { &[][..] })
        .output();
    match ld {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let _ = std::fs::remove_file(&wasm);
            return Err(vec![format!("linking the wasm module failed (`{}` exited with {}):\n{}", wasm_ld, o.status, String::from_utf8_lossy(&o.stderr).trim_end())]);
        }
        Err(e) => return Err(vec![format!("could not run `{}`: {}", wasm_ld, e)]),
    }
    let w = |file: String, text: String| std::fs::write(tmp.join(&file), text).map_err(|e| vec![format!("could not write {}: {}", tmp.join(&file).display(), e)]);
    w(format!("{}.js", name), crate::wasmglue::js(name, &iface))?;
    w(format!("{}.d.ts", name), crate::wasmglue::dts(name, &iface))?;
    w("package.json".to_string(), crate::wasmglue::package_json())?;
    Ok(())
}
