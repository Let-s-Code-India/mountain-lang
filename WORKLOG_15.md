# WORKLOG_15 — Phase 15 (WebAssembly backend)

## Environment recipe
- Sandbox: `apt-get install -y llvm-18-dev libpolly-18-dev zlib1g-dev libzstd-dev` (clang, wasm-ld in /usr/lib/llvm-18/bin and node 22 were already present), then
  `export LLVM_SYS_181_PREFIX=/usr/lib/llvm-18; cd mtnc; cargo test --no-fail-fast`.
- Baseline of the start tree: 1437 passed, 0 failed, 1 ignored, 53 `test result:` lines locally.

## Design decisions so far (M0)
- `#target` is resolved by `src/target.rs` right after parsing (before name resolution). Item blocks splice into the item list, statement blocks into the block (no scope). Dropped names are remembered for the "defined only under" hint.
- `export` = `FnDecl.is_export`; `import "js"` = body-less `FnDecl` with `js_import`.
- `src/wasmrules.rs` holds every static rule of §9.3/§9.5a/§9.12 (1–8) on the flat resolved program of the root package, for both targets.
- Register 146 ruled 2026-12-17: item-level nesting allowed.

## Done
M0 (accepted), M1 (checkpoint-M1): wasm32 target machine, `runtime/mtn_rt_wasm.c` (bump allocator), link with clang + wasm-ld, glue (`src/wasmglue.rs`), `build/run --target wasm`, print equality tests.

## NEXT
M2: size-class allocator in `mtn_rt_wasm.c` (replace `bump`), `__mtn_alloc/__mtn_dealloc/__mtn_live_bytes` exports, `liveBytes()` in the glue, allocator stress tests.
M3: export marshaling (plain types). Library packages for wasm (currently a "milestone M3" message).

## Known gaps / notes
- Recursion depth on wasm is limited by V8 (register 160).
- Large by-value arrays crash codegen natively and on wasm (register 161) — needs a decision.
- `examples/concurrency/lockfree_stack.mtn` packs a tag above bit 48 of a `usize`: not portable to wasm32; it also uses `thread::spawnOS`, so it is outside the equality set.
- 13 concurrency examples and `packages/concurrent_pipeline` mention `thread::spawnOS` (excluded, listed exactly in M6).
- Local baseline: 1437 start; after M1: 1500 passed (see PROGRESS).
