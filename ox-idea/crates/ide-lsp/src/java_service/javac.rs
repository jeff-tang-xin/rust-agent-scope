//! Shadow compiler: `javac` as the diagnostics source of truth.
//!
//! Classes and generated sources go to the per-project shadow directory, never
//! `target/` — the artifact build owns `target/` (the FilerException lesson).
//! `javac` runs with an `@argfile`, so long classpaths stay under the Windows
//! command-line limit.

use super::{CheckOutcome, CompileRequest, DiagnosticProvider, FileDiagnostics};
use ide_core::{CancellationToken, Diagnostic, IdeError, IdeResult, Pos, Range, Severity};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Hard limit for one module check: a slow cold javac is reported, not
/// allowed to hang the save path forever.
pub const TIMEOUT: Duration = Duration::from_secs(120);

/// Errors printed per compile; keeps a badly broken tree from flooding the
/// Problems panel.
const MAX_DIAGS: u32 = 200;

/// `javac` located for a project. `check` is a no-op when the provider was
/// never constructed — callers get `BestEffort` semantics by holding `Option`.
pub struct Javac {
    javac: PathBuf,
}

impl Javac {
    /// Finds `javac` for the project's JDK: the configured VM home first (what
    /// jdtls compiles with), then `JAVA_HOME`, then `PATH`.
    pub fn locate(java_home: Option<&Path>) -> Option<Self> {
        let mut candidates = Vec::new();
        if let Some(home) = java_home {
            candidates.push(javac_in(home));
        }
        if let Some(home) = std::env::var_os("JAVA_HOME") {
            candidates.push(javac_in(Path::new(&home)));
        }
        if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
            return Some(Self { javac: found });
        }
        which("javac").map(|javac| Self { javac })
    }

    /// The executable, for logs and the diagnostics `source` detail.
    pub fn binary(&self) -> &Path {
        &self.javac
    }

    fn command(&self, req: &CompileRequest) -> IdeResult<tokio::process::Command> {
        let args_file = req.output_dir.join("javac.args");
        write_args_file(&args_file, req)?;
        let mut cmd = tokio::process::Command::new(&self.javac);
        // English diagnostics: the parser keys on `error:` / `warning:` / `note:`.
        cmd.arg("-J-Duser.language=en")
            .arg("-J-Duser.country=US")
            .arg("-J-Dfile.encoding=UTF-8")
            .arg("-Xmaxerrs")
            .arg(MAX_DIAGS.to_string())
            .arg("-Xmaxwarns")
            .arg(MAX_DIAGS.to_string())
            .arg(format!("@{}", args_file.display()))
            .current_dir(&req.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        ide_core::process::prepare(cmd.as_std_mut());
        Ok(cmd)
    }
}

impl DiagnosticProvider for Javac {
    fn id(&self) -> &'static str {
        "javac"
    }

    fn check<'a>(
        &'a self,
        req: CompileRequest,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = IdeResult<CheckOutcome>> + Send + 'a>> {
        Box::pin(async move {
            let mut cmd = self.command(&req)?;
            let started = Instant::now();
            let mut child = cmd
                .spawn()
                .map_err(|e| IdeError::internal(format!("javac: cannot start {}: {e}", self.javac.display())))?;
            let pid = child.id().unwrap_or(0);
            // Read the pipes in the background: a compiler chatty on errors
            // must never fill a pipe and stall the child while we wait.
            let stdout_task = read_pipe(child.stdout.take());
            let stderr_task = read_pipe(child.stderr.take());
            let status = tokio::select! {
                _ = cancel.cancelled() => None,
                waited = tokio::time::timeout(TIMEOUT, child.wait()) => match waited {
                    Ok(Ok(status)) => Some(status),
                    Ok(Err(e)) => return Err(IdeError::internal(format!("javac: io error: {e}"))),
                    Err(_) => None,
                },
            };
            let (stdout, stderr, status) = match status {
                Some(status) => {
                    let (stdout, stderr) = tokio::join!(stdout_task, stderr_task);
                    (stdout, stderr, status)
                }
                None if cancel.is_cancelled() => {
                    ide_core::process::kill_tree_of(pid);
                    let _ = child.wait().await;
                    return Err(IdeError::cancelled());
                }
                None => {
                    ide_core::process::kill_tree_of(pid);
                    let _ = child.wait().await;
                    return Ok(CheckOutcome {
                        files: Vec::new(),
                        log_tail: format!("javac: timed out after {}s", TIMEOUT.as_secs()),
                        duration: started.elapsed(),
                        timed_out: true,
                    });
                }
            };
            let stdout = String::from_utf8_lossy(&stdout);
            let stderr = String::from_utf8_lossy(&stderr);
            // javac prints diagnostics on stderr on some platforms and stdout
            // on others; parse the two together rather than guess.
            let files = parse_diagnostics(&req.root, &format!("{stdout}{stderr}"));
            let mut log_tail = String::new();
            if !stderr.trim().is_empty() && files.is_empty() {
                log_tail.push_str(stderr.trim_end());
            }
            let code = status.code().unwrap_or(-1);
            if code > 1 {
                // 2 = cmdline problem, 3 = system error, 4 = compiler crash.
                if !log_tail.is_empty() {
                    log_tail.push('\n');
                }
                log_tail.push_str(&format!("javac: exit code {code}"));
            }
            // javac failed but nothing parsed: keep the raw output, so a locale
            // or format change is diagnosable instead of silently losing errors.
            if code == 1 && files.is_empty() && !stdout.trim().is_empty() {
                if !log_tail.is_empty() {
                    log_tail.push('\n');
                }
                log_tail.push_str("unparsed javac output:\n");
                log_tail.push_str(stdout.trim_end());
            }
            if !log_tail.is_empty() {
                tracing::warn!("javac ({}): {}", req.root.display(), log_tail);
            }
            tracing::debug!(
                "javac: {} source(s), {} file(s) with diagnostics in {:?}",
                req.sources.len(),
                files.len(),
                started.elapsed()
            );
            Ok(CheckOutcome { files, log_tail, duration: started.elapsed(), timed_out: false })
        })
    }
}

fn javac_in(home: &Path) -> PathBuf {
    home.join("bin").join(if cfg!(windows) { "javac.exe" } else { "javac" })
}

/// Drains a child's pipe to the end; `None` (never piped) reads as empty.
async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(mut pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(reader) = pipe.as_mut() {
        let _ = tokio::io::AsyncReadExt::read_to_end(reader, &mut buf).await;
    }
    buf
}

/// Looks `name` up on `PATH`, Windows included (`PATHEXT` honoured).
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<OsString> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .map(|value| value.split(';').filter(|ext| !ext.is_empty()).map(OsString::from).collect())
            .unwrap_or_else(|_| vec![".EXE".into(), ".BAT".into(), ".CMD".into()])
    } else {
        vec![OsString::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let candidate = dir.join(format!("{name}{}", ext.to_string_lossy()));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// javac gets its paths through `@argfile`: a module classpath easily exceeds
/// the Windows command-line limit. Every path is quoted, so spaces survive.
fn write_args_file(path: &Path, req: &CompileRequest) -> IdeResult<()> {
    let mut args = String::new();
    args.push_str(&format!("-d {}\n", quoted(&req.output_dir.join("classes"), req)));
    args.push_str(&format!("-s {}\n", quoted(&req.output_dir.join("generated"), req)));
    if !req.classpath.is_empty() {
        args.push_str("-classpath ");
        args.push_str(&join_paths(&req.classpath));
        args.push('\n');
    }
    if !req.source_paths.is_empty() {
        args.push_str("-sourcepath ");
        args.push_str(&join_paths(&req.source_paths));
        args.push('\n');
    }
    args.push_str("-proc:full\n");
    if let Some(dir) = req.output_dir.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| IdeError::internal(format!("javac: cannot create {}: {e}", dir.display())))?;
    }
    std::fs::create_dir_all(&req.output_dir)
        .map_err(|e| IdeError::internal(format!("javac: cannot create {}: {e}", req.output_dir.display())))?;
    std::fs::create_dir_all(req.output_dir.join("classes")).ok();
    std::fs::create_dir_all(req.output_dir.join("generated")).ok();
    for source in &req.sources {
        args.push_str(&quoted(source, req));
        args.push('\n');
    }
    std::fs::write(path, args).map_err(|e| IdeError::internal(format!("javac: cannot write {}: {e}", path.display())))
}

fn quoted(path: &Path, req: &CompileRequest) -> String {
    format!("\"{}\"", arg_path(&absolute(path, &req.root)))
}

/// javac's `@argfile` parser treats `\` as an escape character, so every path
/// is written with forward slashes (which Windows accepts everywhere).
fn arg_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths.iter().map(|path| format!("\"{}\"", arg_path(path))).collect::<Vec<_>>().join(if cfg!(windows) {
        ";"
    } else {
        ":"
    })
}

fn absolute(path: &Path, root: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { root.join(path) }
}

/// Parses javac's `<path>:<line>: error: <message>` blocks. The lines after a
/// header (symbol/location/caret details) are folded into the message, so one
/// diagnostic stays one row in the Problems panel.
fn parse_diagnostics(root: &Path, output: &str) -> Vec<FileDiagnostics> {
    let mut files: Vec<FileDiagnostics> = Vec::new();
    let mut current: Option<(PathBuf, Diagnostic, String)> = None;
    for line in output.lines() {
        if let Some((path, line_no, severity, message)) = header(line) {
            flush(&mut current, &mut files);
            let diagnostic = Diagnostic {
                range: Range::point(Pos::new(line_no.saturating_sub(1), 0)),
                severity,
                message,
                source: Some("javac".into()),
                code: None,
                unnecessary: false,
                deprecated: false,
                server: Some("javac".into()),
            };
            current = Some((absolute(Path::new(&path), root), diagnostic, String::new()));
        } else if let Some(text) = detail(line) {
            if let Some((_, _, details)) = current.as_mut() {
                if !details.is_empty() {
                    details.push(' ');
                }
                details.push_str(text);
            }
        }
    }
    flush(&mut current, &mut files);
    files
}

fn flush(current: &mut Option<(PathBuf, Diagnostic, String)>, files: &mut Vec<FileDiagnostics>) {
    let Some((path, mut diagnostic, details)) = current.take() else {
        return;
    };
    if !details.trim().is_empty() {
        // javac pads details with runs of spaces; collapse them for the one-line row.
        let details = details.split_whitespace().collect::<Vec<_>>().join(" ");
        diagnostic.message = format!("{} — {details}", diagnostic.message);
    }
    match files.iter_mut().find(|file| file.path == path) {
        Some(file) => file.items.push(diagnostic),
        None => files.push(FileDiagnostics { path, items: vec![diagnostic] }),
    }
}

/// `<path>:<line>: <severity>: <message>`; paths with colons (Windows drives)
/// are split on the last colon before the marker.
fn header(line: &str) -> Option<(String, u32, Severity, String)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    for (marker, severity) in
        [(": error: ", Severity::Error), (": warning: ", Severity::Warning), (": note: ", Severity::Info)]
    {
        let Some(index) = line.find(marker) else {
            continue;
        };
        let head = &line[..index];
        let message = line[index + marker.len()..].trim();
        if message.is_empty() {
            continue;
        }
        let (path, number) = head.rsplit_once(':')?;
        let line_no = number.parse::<u32>().ok()?;
        return Some((path.to_string(), line_no, severity, message.to_string()));
    }
    None
}

/// A detail line under a diagnostic (javac's `symbol:` / `location:` / …).
/// Source-text lines and caret markers under the header are skipped: they
/// carry no diagnostic information and would bloat the Problems row.
fn detail(line: &str) -> Option<&str> {
    if !line.starts_with([' ', '\t']) {
        return None;
    }
    let text = line.trim();
    let (tag, rest) = text.split_once(':')?;
    let tag = tag.trim();
    let known = ["symbol", "location", "required", "found", "reason", "type"].iter().any(|known| tag == *known);
    if !known || rest.trim().is_empty() {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_errors_warnings_and_notes() {
        let output = "\
src/demo/Foo.java:3: error: cannot find symbol
    var x = bar;
            ^
  symbol:   variable bar
  location: class Foo
src/demo/Foo.java:8: warning: [rawtypes] found raw type: List
    List list = new ArrayList();
    ^
src/demo/Foo.java:1: note: Some input files use unchecked or unsafe operations.
2 errors
";
        let files = parse_diagnostics(Path::new("C:/proj"), output);
        assert_eq!(files.len(), 1, "{files:?}");
        let file = &files[0];
        assert_eq!(file.path, PathBuf::from("C:/proj/src/demo/Foo.java"));
        assert_eq!(file.items.len(), 3, "{:?}", file.items);
        let [error, warning, note] = &file.items[..] else { panic!() };
        assert_eq!(error.severity, Severity::Error);
        assert_eq!(error.range, Range::point(Pos::new(2, 0)));
        assert_eq!(error.message, "cannot find symbol — symbol: variable bar location: class Foo");
        assert_eq!(error.source.as_deref(), Some("javac"));
        assert_eq!(error.server.as_deref(), Some("javac"));
        assert_eq!(warning.severity, Severity::Warning);
        assert_eq!(warning.message, "[rawtypes] found raw type: List");
        assert_eq!(note.severity, Severity::Info);
        assert_eq!(note.range.start.line, 0);
    }

    #[test]
    fn groups_by_file_and_keeps_absolute_paths() {
        let output = "\
src/a/A.java:2: error: boom
src/b/B.java:1: error: bang
src/a/A.java:7: error: boom again
";
        let files = parse_diagnostics(Path::new("C:/proj"), output);
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!(files[0].path, Path::new("C:/proj").join("src/a/A.java"));
        assert_eq!(files[0].items.len(), 2);
        assert_eq!(files[1].path, Path::new("C:/proj").join("src/b/B.java"));
    }

    #[test]
    fn absolute_paths_skip_the_module_root() {
        let root = std::env::temp_dir();
        let output = format!("{}:3: error: boom\n", root.join("A.java").display());
        let files = parse_diagnostics(&root, &output);
        assert_eq!(files[0].path, root.join("A.java"));
    }

    #[test]
    fn ignores_non_diagnostic_output() {
        let output = "\
Note: Some messages have been simplified; recompile with -Xdiags:verbose to get full output
javac: file not found: Nope.java
Usage: javac <options> <source files>
";
        assert!(parse_diagnostics(Path::new("C:/proj"), output).is_empty());
    }

    #[test]
    fn argfile_quotes_every_path() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("shadow");
        let req = CompileRequest {
            root: PathBuf::from("C:/proj"),
            sources: vec![PathBuf::from("src/a b/Foo.java")],
            classpath: vec![PathBuf::from("C:/jars/demo 1.0.jar")],
            source_paths: Vec::new(),
            output_dir: output_dir.clone(),
        };
        let args_file = dir.path().join("javac.args");
        write_args_file(&args_file, &req).unwrap();
        let text = std::fs::read_to_string(&args_file).unwrap();
        // Paths with spaces stay quoted; relative sources resolve against the module root.
        assert!(text.contains(&format!("\"{}\"", arg_path(&output_dir.join("classes")))), "{text}");
        assert!(text.contains("src/a b/Foo.java\""), "{text}");
        assert!(text.contains("\"C:/jars/demo 1.0.jar\""), "{text}");
        assert!(!text.contains('\\'), "argfile paths must not carry backslashes: {text}");
        assert!(!text.contains("-encoding"), "the output encoding comes from -J-Dfile.encoding");
    }

    #[test]
    fn detail_lines_keep_symbol_and_location_only() {
        assert_eq!(detail("    var x = bar;"), None, "source text is not a detail");
        assert_eq!(detail("            ^"), None, "caret markers are noise");
        assert_eq!(detail("  symbol:   variable bar"), Some("symbol:   variable bar"));
        assert_eq!(detail("  location: class Foo"), Some("location: class Foo"));
        assert_eq!(detail("  required: java.lang.String"), Some("required: java.lang.String"));
    }

    /// Runs the real `javac` when one is installed; skipped otherwise (CI
    /// images often carry a JRE without the compiler).
    #[tokio::test]
    async fn compiles_a_broken_file_for_real() {
        let Some(javac) = Javac::locate(None) else {
            eprintln!("javac not found, skipping the integration check");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir_all(root.join("src/main/java/demo")).unwrap();
        std::fs::create_dir_all(root.join("src/test/java")).unwrap();
        let source = root.join("src/main/java/demo/Broken.java");
        std::fs::write(&source, "package demo;\n\nclass Broken {\n    void run() {\n        missing();\n    }\n}\n")
            .unwrap();
        let req = CompileRequest {
            root: root.clone(),
            sources: vec![PathBuf::from("src/main/java/demo/Broken.java")],
            classpath: Vec::new(),
            source_paths: vec![root.join("src/main/java")],
            output_dir: dir.path().join("shadow"),
        };
        let cancel = CancellationToken::new();
        let outcome = javac.check(req.clone(), &cancel).await.unwrap();
        assert!(!outcome.timed_out, "{:?}", outcome.log_tail);
        assert_eq!(outcome.files.len(), 1, "files={:?} log={:?}", outcome.files, outcome.log_tail);
        let file = &outcome.files[0];
        assert_eq!(file.path, source);
        assert_eq!(file.items.len(), 1, "{:?}", file.items);
        let item = &file.items[0];
        assert_eq!(item.severity, Severity::Error);
        assert_eq!(item.range.start.line, 4, "the call site is line 5, 0-based 4");
        assert!(item.message.contains("cannot find symbol"), "{}", item.message);
        assert_eq!(item.source.as_deref(), Some("javac"));

        // A clean file produces no diagnostics and does leave classes behind
        // (outside the module tree: never in target/, never clobbering jdtls).
        std::fs::write(&source, "package demo;\n\nclass Fixed {\n    void run() { }\n}\n").unwrap();
        let outcome = javac.check(req, &cancel).await.unwrap();
        assert!(outcome.files.is_empty(), "{:?}", outcome.files);
        assert!(outcome.log_tail.is_empty(), "{}", outcome.log_tail);
        assert!(dir.path().join("shadow/classes/demo/Fixed.class").is_file());
        let _ = std::fs::remove_file(dir.path().join("shadow/classes/demo/Fixed.class"));
    }
}
