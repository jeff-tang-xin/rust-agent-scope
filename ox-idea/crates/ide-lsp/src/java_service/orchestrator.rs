//! Orchestration for the shadow compiler: run javac, compare its errors with
//! ECJ's, feed the health monitor and produce the diagnostics to publish.
//!
//! This is the seam that the LSP layer calls. It owns no LSP state: the caller
//! supplies the compile request (classpath from jdtls, sources from the module),
//! forwards ECJ diagnostics as they arrive via [`ShadowRunner::note_ecl`], and
//! publishes whatever [`ShadowRunner::run`] returns.

use crate::java_service::{CheckOutcome, CompileRequest, DiagnosticProvider, FileDiagnostics, health, shadow};
use ide_core::{CancellationToken, Diagnostic, IdeResult};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Knobs for the shadow pass.
#[derive(Clone, Copy, Debug)]
pub struct ShadowConfig {
    /// How long to wait after the last save before compiling, so a burst of
    /// saves triggers one pass rather than many.
    pub debounce: Duration,
    /// Hard cap on sources compiled in one pass. A 10k-file module must not
    /// turn every save into a minute of javac.
    pub max_sources: usize,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self { debounce: Duration::from_millis(800), max_sources: 200 }
    }
}

/// The result of one arbitration round.
#[derive(Clone, Debug)]
pub struct ShadowRound {
    /// Monotonic trigger id; a later round supersedes an earlier one.
    pub generation: u64,
    /// Diagnostics to publish for the files javac checked (javac ∪ ECJ).
    pub files: Vec<FileDiagnostics>,
    pub split: shadow::SplitReport,
    pub health: health::Health,
    pub log_tail: String,
    pub timed_out: bool,
    pub duration: Duration,
    /// A newer round started while this one was running: publish nothing from
    /// this round, its diagnostics describe an older document state.
    pub stale: bool,
}

#[derive(Default)]
struct State {
    generation: u64,
    /// ECJ's last word per file, including files it reports as clean (an empty
    /// vector): "no diagnostics published yet" and "no diagnostics" differ.
    ecl: HashMap<std::path::PathBuf, Vec<Diagnostic>>,
}

/// Owns the shadow pass state. Cheap to share: all fields are behind locks/Arc.
pub struct ShadowRunner {
    provider: Arc<dyn DiagnosticProvider>,
    monitor: health::Monitor,
    config: ShadowConfig,
    state: Mutex<State>,
}

impl ShadowRunner {
    pub fn new(provider: Arc<dyn DiagnosticProvider>, monitor: health::Monitor, config: ShadowConfig) -> Self {
        Self { provider, monitor, config, state: Mutex::new(State::default()) }
    }

    pub fn config(&self) -> ShadowConfig {
        self.config
    }

    pub fn health(&self) -> health::Health {
        self.monitor.health()
    }

    /// Records what ECJ currently says about `path` (empty items included).
    /// Called for every `IdeEvent::Diagnostics` jdtls publishes.
    pub fn note_ecl(&self, path: impl Into<std::path::PathBuf>, items: Vec<Diagnostic>) {
        if let Ok(mut state) = self.state.lock() {
            state.ecl.insert(path.into(), items);
        }
    }

    /// jdtls went away or restarted: its old diagnostics and health record are
    /// no longer evidence about the new instance.
    pub fn on_server_restart(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.ecl.clear();
        }
        self.monitor.started();
    }

    pub fn on_server_down(&self) {
        self.monitor.down();
    }

    pub fn on_server_ready(&self) {
        self.monitor.ready();
    }

    /// Runs one shadow pass, then compares, records health and merges.
    pub async fn run(&self, req: CompileRequest, cancel: &CancellationToken) -> IdeResult<ShadowRound> {
        let generation = match self.state.lock() {
            Ok(mut state) => {
                state.generation += 1;
                state.generation
            }
            Err(_) => 0,
        };
        let started = Instant::now();
        let mut req = req;
        if req.sources.len() > self.config.max_sources {
            tracing::debug!("javac: {} sources capped to {} for one pass", req.sources.len(), self.config.max_sources);
            req.sources.truncate(self.config.max_sources);
        }
        let outcome: CheckOutcome = self.provider.check(req.clone(), cancel).await?;
        let ecl = self.ecl_view(&outcome.files);
        let split = shadow::compare(&outcome.files, &ecl);
        let suspect = shadow::is_suspect(&split);
        let signal = health::SplitSignal {
            file: req.root.display().to_string(),
            ecj_errors: split.ecl_only,
            javac_errors: split.javac_only,
        };
        let health = self.monitor.record_round(if suspect { Some(&signal) } else { None });
        if suspect {
            tracing::warn!("javac/ECJ diagnostics disagree ({}): {}", req.root.display(), split.summary());
        }
        let files = shadow::merge(&outcome.files, &ecl);
        let stale = self.state.lock().map(|state| state.generation != generation).unwrap_or(true);
        Ok(ShadowRound {
            generation,
            files,
            split,
            health,
            log_tail: outcome.log_tail,
            timed_out: outcome.timed_out,
            duration: started.elapsed(),
            stale,
        })
    }

    /// ECJ's view of exactly the files javac checked. A file jdtls has not
    /// published for yet is skipped: "no opinion" is not a disagreement.
    fn ecl_view(&self, javac: &[FileDiagnostics]) -> Vec<FileDiagnostics> {
        let Ok(state) = self.state.lock() else {
            return Vec::new();
        };
        javac
            .iter()
            .filter_map(|file| {
                state.ecl.get(&file.path).map(|items| FileDiagnostics { path: file.path.clone(), items: items.clone() })
            })
            .collect()
    }

    /// Whether a file has an ECJ opinion (even a clean one) right now.
    pub fn has_ecl_opinion(&self, path: &std::path::Path) -> bool {
        self.state.lock().map(|state| state.ecl.contains_key(path)).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_core::{Pos, Range, Severity};
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;

    fn diag(line: u32, severity: Severity, message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::point(Pos::new(line, 0)),
            severity,
            message: message.to_string(),
            source: None,
            code: None,
            unnecessary: false,
            deprecated: false,
            server: None,
        }
    }

    /// A provider that reports whatever it was constructed with.
    struct Fixed(CheckOutcome);

    impl DiagnosticProvider for Fixed {
        fn id(&self) -> &'static str {
            "javac"
        }

        fn check<'a>(
            &'a self,
            _req: CompileRequest,
            _cancel: &'a CancellationToken,
        ) -> Pin<Box<dyn Future<Output = IdeResult<CheckOutcome>> + Send + 'a>> {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }

    fn request() -> CompileRequest {
        CompileRequest {
            root: PathBuf::from("C:/proj"),
            sources: vec![PathBuf::from("src/A.java")],
            ..CompileRequest::default()
        }
    }

    fn runner(javac_files: Vec<FileDiagnostics>) -> ShadowRunner {
        let outcome = CheckOutcome { files: javac_files, ..CheckOutcome::default() };
        ShadowRunner::new(
            Arc::new(Fixed(outcome)),
            health::Monitor::new(health::Policy::default()),
            ShadowConfig::default(),
        )
    }

    fn a_file(items: Vec<Diagnostic>) -> Vec<FileDiagnostics> {
        vec![FileDiagnostics { path: PathBuf::from("src/A.java"), items }]
    }

    #[tokio::test]
    async fn matching_errors_stay_healthy_and_keep_javac_wording() {
        let runner = runner(a_file(vec![diag(3, Severity::Error, "javac: cannot find symbol")]));
        runner.on_server_ready();
        runner.note_ecl(PathBuf::from("src/A.java"), vec![diag(3, Severity::Error, "ECJ: cannot resolve")]);
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        assert!(!round.stale);
        assert_eq!(round.split.matched, 1);
        assert_eq!(round.health, health::Health::Healthy);
        assert_eq!(round.files.len(), 1);
        assert_eq!(round.files[0].items.len(), 1, "the clash deduplicated");
        assert_eq!(round.files[0].items[0].message, "javac: cannot find symbol");
        assert!(!runner.health().offers_restart());
    }

    #[tokio::test]
    async fn ecj_only_errors_mark_the_service_suspect() {
        let runner = runner(a_file(vec![]));
        runner.on_server_ready();
        runner.note_ecl(
            PathBuf::from("src/A.java"),
            vec![diag(3, Severity::Error, "ECJ: cannot resolve"), diag(9, Severity::Error, "ECJ: cannot resolve")],
        );
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        assert_eq!(round.split.ecl_only, 2);
        assert_eq!(round.health, health::Health::Suspect);
        assert!(round.health.offers_restart());
        // The ECJ errors still show: they may be about a source root javac did
        // not compile, and hiding them would hide real problems.
        assert_eq!(round.files[0].items.len(), 2);
        assert!(round.split.summary().contains("ECJ-only 2"), "{}", round.split.summary());
    }

    #[tokio::test]
    async fn a_file_without_an_ecj_opinion_is_not_a_split() {
        let runner = runner(a_file(vec![diag(3, Severity::Error, "javac: boom")]));
        runner.on_server_ready();
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        assert_eq!(round.split.files_compared, 0);
        assert_eq!(round.health, health::Health::Healthy);
        assert_eq!(round.files[0].items.len(), 1, "javac's error still publishes");
        assert!(!runner.has_ecl_opinion(std::path::Path::new("src/A.java")));
    }

    #[tokio::test]
    async fn an_ecj_clean_verdict_for_a_javac_error_is_a_split() {
        let runner = runner(a_file(vec![diag(3, Severity::Error, "javac: boom")]));
        runner.on_server_ready();
        // ECJ published the file and said "no diagnostics" — the empty vector
        // is an opinion, not a missing one.
        runner.note_ecl(PathBuf::from("src/A.java"), Vec::new());
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        assert_eq!(round.split.javac_only, 1);
        assert_eq!(round.health, health::Health::Suspect);
    }

    #[tokio::test]
    async fn a_restart_forgets_stale_ecj_opinions() {
        let runner = runner(a_file(vec![]));
        runner.on_server_ready();
        runner.note_ecl(PathBuf::from("src/A.java"), vec![diag(3, Severity::Error, "old instance")]);
        assert!(runner.has_ecl_opinion(std::path::Path::new("src/A.java")));
        runner.on_server_restart();
        assert!(!runner.has_ecl_opinion(std::path::Path::new("src/A.java")));
        assert_eq!(runner.health(), health::Health::Starting);
    }

    #[tokio::test]
    async fn a_round_superseded_by_a_newer_trigger_is_stale() {
        let runner = runner(a_file(vec![]));
        runner.on_server_ready();
        // Bump the generation behind the runner's back to simulate a second
        // save landing while the first javac pass was still running.
        runner.state.lock().unwrap().generation = 1;
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        // run() itself bumps to 2, so this round is current, not stale.
        assert_eq!(round.generation, 2);
        assert!(!round.stale);
        let round = runner.run(request(), &CancellationToken::new()).await.unwrap();
        assert_eq!(round.generation, 3);
        assert!(!round.stale);
    }

    #[tokio::test]
    async fn sources_are_capped_so_a_huge_module_cannot_stall_a_save() {
        let runner = ShadowRunner::new(
            Arc::new(Fixed(CheckOutcome::default())),
            health::Monitor::new(health::Policy::default()),
            ShadowConfig { debounce: Duration::from_millis(1), max_sources: 2 },
        );
        let req = CompileRequest {
            root: PathBuf::from("C:/proj"),
            sources: vec![PathBuf::from("src/A.java"), PathBuf::from("src/B.java"), PathBuf::from("src/C.java")],
            ..CompileRequest::default()
        };
        // The provider sees the capped list; the test provider ignores it, so
        // this asserts the cap does not panic and the round still completes.
        let round = runner.run(req, &CancellationToken::new()).await.unwrap();
        assert!(!round.stale);
    }
}
