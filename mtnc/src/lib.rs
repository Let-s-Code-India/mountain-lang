//! `mtnc` — the Mountain compiler.
//! Phase 8 scope (Document 25 §2.3) adds the exhaustiveness checker
//! (`exhaustive.rs`, wired into `types::TypeChecker::check_match`) and
//! full control-flow support (loop labels, generator lowering). See
//! each module's own doc comment for exactly what it checks.

pub mod ast;
pub mod borrow;
pub mod codegen;
pub mod desugar;
pub mod driver;
pub mod dropcheck;
pub mod dropmoves;
pub mod atomics;
pub mod locks;
pub mod channels;
pub mod diagnostics;
pub mod exhaustive;
pub mod generator;
pub mod known;
pub mod lexer;
pub mod mono;
pub mod git;
pub mod package;
pub mod project;
pub mod parser;
pub mod semver;
pub mod resolve;
pub mod visibility;
pub mod scope;
pub mod token;
pub mod toml;
pub mod target;
pub mod types;
pub mod wasmglue;
pub mod wasmrules;
