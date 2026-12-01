//! Java service layer: shadow compiler, diagnostics arbitration and health.
//!
//! This is an additive layer on top of `jdtls.rs` and `server.rs`; the
//! existing jdtls start-up, navigation and completion paths stay untouched.
//! The [`DiagnosticProvider`] shape is language-agnostic on purpose — `rustc
//! --check`, `tsc --noEmit` and friends can plug into the same trait later.

pub mod classpath;
pub mod health;
pub mod javac;
pub mod orchestrator;
pub mod shadow;

use ide_core::{CancellationToken, Diagnostic, IdeResult};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

/// One compilation request. Language-agnostic: javac today, other
/// `--no-emit`-style checkers later.
#[derive(Clone, Debug, Default)]
pub struct CompileRequest {
    /// Module root; the compiler's working directory.
    pub root: PathBuf,
    /// Source files to compile in this pass.
    pub sources: Vec<PathBuf>,
    /// Compile classpath, normally from jdtls `java.project.getClasspaths`
    /// (or the classpath cache when jdtls is not up yet).
    pub classpath: Vec<PathBuf>,
    /// Source roots (`-sourcepath`) for cross-file resolution.
    pub source_paths: Vec<PathBuf>,
    /// Where to put classes and generated sources. Never `target/`: the
    /// artifact build owns that directory (FilerException lesson).
    pub output_dir: PathBuf,
}

/// Diagnostics of one file, as a compiler reported them.
#[derive(Clone, Debug)]
pub struct FileDiagnostics {
    pub path: PathBuf,
    pub items: Vec<Diagnostic>,
}

/// Outcome of one check.
#[derive(Clone, Debug, Default)]
pub struct CheckOutcome {
    pub files: Vec<FileDiagnostics>,
    /// Tail of the compiler's output, for the console when something is off.
    pub log_tail: String,
    pub duration: Duration,
    /// The compiler was killed on timeout and the diagnostics may be partial.
    pub timed_out: bool,
}

/// A compiler consulted for diagnostics. The `id` is also what the produced
/// [`ide_core::IdeEvent::Diagnostics`] carry as `source`.
pub trait DiagnosticProvider: Send + Sync {
    fn id(&self) -> &'static str;

    /// Runs one check. Cancelling kills the child process.
    fn check<'a>(
        &'a self,
        req: CompileRequest,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = IdeResult<CheckOutcome>> + Send + 'a>>;
}

/// How a feature may behave when jdtls is down. Declared on call sites so the
/// compiler — not a doc comment — enforces the degradation contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdtlsDependency {
    /// Works with jdtls gone (local tree-sitter / index / shadow compiler).
    None,
    /// Better with jdtls, useful without (e.g. symbols from index + LSP merge).
    BestEffort,
    /// Needs a live jdtls (refactoring, semantic commands).
    Required,
}
