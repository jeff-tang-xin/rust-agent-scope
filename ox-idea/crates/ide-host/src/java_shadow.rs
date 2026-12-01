//! Java shadow compiler: `javac` as a second opinion over jdtls's ECJ.
//!
//! Installed on project open, but quiet until it knows a classpath jdtls itself
//! resolved. Compiling against a partial classpath would turn every
//! unresolvable import into a false error, and a false error is worse than no
//! second opinion at all — so the first save of a module only starts the
//! classpath lookup, and passes begin with the next one.
//!
//! The classpath is cached per project ([`ClasspathCache`]) so a later session
//! does not have to wait for jdtls: the cache carries the epoch it was resolved
//! under and every entry is checked for existence when the module is used.

use crate::Project;
use ide_core::CancellationToken;
use ide_lsp::java_service::CompileRequest;
use ide_lsp::java_service::classpath::{CachedClasspath, ClasspathCache};
use ide_lsp::java_service::health::Health;
use ide_lsp::java_service::javac::Javac;
use ide_lsp::java_service::orchestrator::{ShadowConfig, ShadowRunner, ShadowScheduler};
use ide_workspace::SettingsStore;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Build files that mark a module root; a nested `build.gradle` beats the
/// `settings.gradle` of the aggregator above it.
const MODULE_FILES: [&str; 3] = ["pom.xml", "build.gradle", "build.gradle.kts"];
const AGGREGATOR_FILES: [&str; 2] = ["settings.gradle", "settings.gradle.kts"];

/// Source roots to assume when the module has them (Maven / Gradle layout).
const SOURCE_ROOTS: [&str; 2] = ["src/main/java", "src/test/java"];

/// How long a failed lookup keeps the next save from asking jdtls again.
const LOOKUP_BACKOFF: Duration = Duration::from_secs(30);

/// Delay before the shadow compiler is installed: the first frame is not its
/// concern, and JDK detection may touch the disk.
const INSTALL_DELAY: Duration = Duration::from_millis(200);

/// Hygiene for the status bar: how the Java service is doing, and whether the
/// UI may offer a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct JavaShadowHealth {
    /// `starting` | `healthy` | `degraded` | `suspect` | `corrupt` | `down`.
    pub state: String,
    /// One line for the UI.
    pub label: String,
    /// The diagnostics of the two compilers disagree (or jdtls is down).
    pub offers_restart: bool,
}

impl JavaShadowHealth {
    pub fn of(health: Health) -> Self {
        let state = match health {
            Health::Starting => "starting",
            Health::Healthy => "healthy",
            Health::Degraded => "degraded",
            Health::Suspect => "suspect",
            Health::Corrupt => "corrupt",
            Health::Down => "down",
        };
        Self { state: state.into(), label: health.label().into(), offers_restart: health.offers_restart() }
    }
}

/// A module's classpath as jdtls resolved it, with the epoch it belongs to.
#[derive(Clone, Debug)]
struct ModuleClasspath {
    epoch: String,
    class_paths: Vec<PathBuf>,
    source_paths: Vec<PathBuf>,
    java_home: Option<PathBuf>,
}

pub struct JavaShadow {
    me: Weak<JavaShadow>,
    root: PathBuf,
    /// `javac` classes and generated sources; never `target/`.
    shadow_dir: PathBuf,
    cache: ClasspathCache,
    modules: Mutex<HashMap<PathBuf, ModuleClasspath>>,
    /// Modules whose last lookup failed, and when: a broken import must not
    /// make every save talk to jdtls.
    failures: Mutex<HashMap<PathBuf, Instant>>,
    /// One classpath lookup at a time (they are jdtls commands, not free).
    looking_up: AtomicBool,
    /// Weak: the manager owns the shadow hooks, so a strong edge back would
    /// leak the project (and its jdtls process) for the life of the app.
    lsp: Weak<ide_lsp::LspManager>,
    settings: Arc<SettingsStore>,
    handle: tokio::runtime::Handle,
}

/// Wires the shadow compiler into `project`, off the project-open path: JDK
/// detection may scan a few directories and must not delay the first frame.
///
/// Only the pieces the shadow needs are captured, never the project itself:
/// closing a project must drop it even while the install is still pending.
pub fn install(project: &Arc<Project>, handle: &tokio::runtime::Handle) {
    let root = project.root.clone();
    if !looks_java(&root) {
        // Not a Java project: no reason to detect a JDK on every open.
        return;
    }
    let lsp = Arc::downgrade(&project.lsp);
    let settings = project.settings.clone();
    let cache_dir = project.cache_dir.clone();
    let handle = handle.clone();
    // A plain thread rather than `spawn_blocking`: a blocking task keeps the
    // runtime's shutdown waiting, and only the caller's lifetime matters here.
    let spawned = std::thread::Builder::new().name("javac-shadow".into()).spawn(move || {
        std::thread::sleep(INSTALL_DELAY);
        install_now(ShadowSite { root, cache_dir, lsp, settings }, &handle);
    });
    if let Err(e) = spawned {
        tracing::warn!("javac shadow: install thread: {e}");
    }
}

/// What the shadow is built from, lifted out of the project at install time.
struct ShadowSite {
    root: PathBuf,
    cache_dir: PathBuf,
    lsp: Weak<ide_lsp::LspManager>,
    settings: Arc<SettingsStore>,
}

fn install_now(site: ShadowSite, handle: &tokio::runtime::Handle) {
    let ShadowSite { root, cache_dir, lsp, settings } = site;
    let Some(manager) = lsp.upgrade() else {
        return;
    };
    let effective = settings.effective();
    let Some(jdk) = ide_sdk::apply::module_jdk(&root, &root, &effective) else {
        tracing::debug!("javac shadow: no project JDK, staying off");
        return;
    };
    let Some(javac) = Javac::locate(Some(&jdk.home)) else {
        tracing::debug!("javac shadow: no javac under {}, staying off", jdk.home.display());
        return;
    };
    tracing::info!("javac shadow: enabled with {}", javac.binary().display());
    let runner = Arc::new(ShadowRunner::new(
        Arc::new(javac),
        ide_lsp::java_service::health::Monitor::new(Default::default()),
        ShadowConfig::default(),
    ));
    let scheduler = Arc::new(ShadowScheduler::new(runner, handle.clone()));
    let lsp = Arc::downgrade(&manager);
    let shadow = Arc::new_cyclic(|me| JavaShadow {
        me: me.clone(),
        root,
        shadow_dir: cache_dir.join("javac-shadow"),
        cache: ClasspathCache::new(cache_dir),
        modules: Mutex::default(),
        failures: Mutex::default(),
        looking_up: AtomicBool::new(false),
        lsp,
        settings,
        handle: handle.clone(),
    });
    manager.set_java_shadow(Some(scheduler));
    manager.set_shadow_request_hook(Arc::new(move |path| shadow.request_for(path)));
}

impl JavaShadow {
    /// The compile request for a saved file, or `None` while the module has no
    /// classpath yet (the lookup is started in the background).
    fn request_for(&self, saved: &Path) -> Option<CompileRequest> {
        let module = self.module_of(saved);
        let known = self.modules.lock().get(&module).cloned();
        let state = match known {
            // The JDK or the import configuration changed since the lookup:
            // that classpath describes a different project.
            Some(state) if self.cache.epoch(state.java_home.as_deref()) == state.epoch => state,
            _ => {
                self.lookup_soon(module);
                return None;
            }
        };
        Some(CompileRequest {
            root: module.clone(),
            sources: vec![saved.to_path_buf()],
            classpath: state.class_paths,
            source_paths: state.source_paths,
            output_dir: self.shadow_dir.join(module_key(&module)),
        })
    }

    /// The module a saved file belongs to: the nearest build file above it,
    /// else the nearest aggregator (`settings.gradle`), else the project root.
    fn module_of(&self, saved: &Path) -> PathBuf {
        module_root(&self.root, saved)
    }

    /// Starts a classpath lookup for `module` if a recent one did not fail.
    fn lookup_soon(&self, module: PathBuf) {
        if let Some(at) = self.failures.lock().get(&module)
            && at.elapsed() < LOOKUP_BACKOFF
        {
            return;
        }
        let Some(shadow) = self.me.upgrade() else {
            return;
        };
        if shadow.looking_up.swap(true, Ordering::AcqRel) {
            return;
        }
        self.handle.spawn(async move { shadow.lookup(module).await });
    }

    /// Asks jdtls for the module's classpath and remembers it (memory and disk).
    async fn lookup(self: Arc<Self>, module: PathBuf) {
        let _guard = FlagGuard(&self.looking_up);
        let Some(lsp) = self.lsp.upgrade() else {
            return;
        };
        let cancel = CancellationToken::new();
        let classpath = match lsp.java_classpath(&module, false, &cancel).await {
            Ok(classpath) => classpath,
            Err(e) => {
                tracing::debug!("javac shadow: classpath of {}: {e}", module.display());
                self.failures.lock().insert(module, Instant::now());
                return;
            }
        };
        // Entries jdtls lists but this machine lost (a cleaned Maven repo) stay
        // out: javac would report every use of them as unresolved.
        let class_paths: Vec<PathBuf> =
            classpath.class_paths.iter().map(PathBuf::from).filter(|path| path.is_dir() || path.is_file()).collect();
        if class_paths.is_empty() {
            tracing::debug!("javac shadow: no usable classpath for {}", module.display());
            self.failures.lock().insert(module, Instant::now());
            return;
        }
        let java_home = ide_sdk::apply::module_jdk(&self.root, &module, &self.settings.effective())
            .map(|jdk| jdk.home)
            .filter(|home| home.is_dir());
        let source_paths = source_roots(&module);
        let epoch = self.cache.epoch(java_home.as_deref());
        let cached = CachedClasspath {
            epoch: epoch.clone(),
            class_paths: class_paths.clone(),
            source_paths: source_paths.clone(),
            java_home: java_home.clone(),
        };
        if let Err(e) = self.cache.store(&cached) {
            tracing::warn!("javac shadow: {e}");
        }
        tracing::info!("javac shadow: {} classpath entries for {}", class_paths.len(), module.display());
        self.modules.lock().insert(module.clone(), ModuleClasspath { epoch, class_paths, source_paths, java_home });
        self.failures.lock().remove(&module);
    }
}

/// Whether `root` looks like a Java project: a build file, the Maven layout,
/// or Java sources in the root itself. Cheap on purpose — it runs on every
/// project open, before any JDK is looked up.
fn looks_java(root: &Path) -> bool {
    MODULE_FILES.iter().chain(AGGREGATOR_FILES.iter()).any(|name| root.join(name).is_file())
        || root.join("src/main/java").is_dir()
        || std::fs::read_dir(root).is_ok_and(|entries| {
            entries.flatten().any(|entry| entry.path().extension().is_some_and(|ext| ext == "java"))
        })
}

/// The module a saved file belongs to: the nearest build file above it, else
/// the nearest aggregator (`settings.gradle`), else `root`.
fn module_root(root: &Path, saved: &Path) -> PathBuf {
    let mut dir = saved.parent().unwrap_or(root);
    let mut aggregator: Option<PathBuf> = None;
    loop {
        if MODULE_FILES.iter().any(|name| dir.join(name).is_file()) {
            return dir.to_path_buf();
        }
        if aggregator.is_none() && AGGREGATOR_FILES.iter().any(|name| dir.join(name).is_file()) {
            aggregator = Some(dir.to_path_buf());
        }
        if dir == root {
            break;
        }
        match dir.parent() {
            Some(parent) if parent.starts_with(root) => dir = parent,
            _ => break,
        }
    }
    aggregator.unwrap_or_else(|| root.to_path_buf())
}

/// Source roots of a module: what jdtls reported is not exposed by
/// `java.project.getClasspaths`, so the layout conventions stand in.
fn source_roots(module: &Path) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = SOURCE_ROOTS.iter().map(|rel| module.join(rel)).filter(|path| path.is_dir()).collect();
    if roots.is_empty() {
        // An unusual layout: let javac find sources under `src`.
        let src = module.join("src");
        if src.is_dir() {
            return vec![src];
        }
    }
    roots
}

/// Health of the Java service for one window (`None` when the shadow compiler
/// was never installed, i.e. no JDK).
pub fn health_of(project: &Project) -> Option<JavaShadowHealth> {
    project.lsp.java_shadow_health().map(JavaShadowHealth::of)
}

struct FlagGuard<'a>(&'a AtomicBool);

impl Drop for FlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A stable short name for a module's shadow output directory.
fn module_key(module: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(module.to_string_lossy().as_bytes());
    let hex = hasher.finalize().to_hex().to_string();
    hex[..12.min(hex.len())].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_build_file_names_the_module() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("pom.xml"), "<project/>").unwrap();
        std::fs::create_dir_all(root.join("api/src/main/java/com/acme")).unwrap();
        std::fs::write(root.join("api/pom.xml"), "<project/>").unwrap();
        let file = root.join("api/src/main/java/com/acme/A.java");
        assert_eq!(module_root(root, &file), root.join("api"));
    }

    #[test]
    fn a_file_outside_a_module_falls_back_to_the_project_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("pom.xml"), "<project/>").unwrap();
        let file = root.join("tools/Snippet.java");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert_eq!(module_root(root, &file), root);
    }

    #[test]
    fn an_aggregator_names_the_module_when_no_build_file_does() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("settings.gradle"), "include 'app'").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
        let file = root.join("app/src/main/java/A.java");
        assert_eq!(module_root(root, &file), root, "the aggregator root stands in");
    }

    #[test]
    fn source_roots_prefer_the_java_layouts_and_fall_back_to_src() {
        let temp = tempfile::tempdir().unwrap();
        let module = temp.path();
        std::fs::create_dir_all(module.join("src/main/java")).unwrap();
        std::fs::create_dir_all(module.join("src/test/java")).unwrap();
        assert_eq!(
            source_roots(module),
            vec![module.join("src/main/java"), module.join("src/test/java")],
            "both roots, in the order javac should search them"
        );

        let odd = temp.path().join("odd");
        std::fs::create_dir_all(odd.join("src/com/acme")).unwrap();
        assert_eq!(source_roots(&odd), vec![odd.join("src")], "an unusual layout keeps src");

        let empty = temp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(source_roots(&empty).is_empty());
    }

    #[test]
    fn module_keys_are_distinct_and_short() {
        let one = module_key(Path::new("/work/api"));
        let two = module_key(Path::new("/work/web"));
        assert_eq!(one.len(), 12);
        assert_ne!(one, two);
        assert_eq!(module_key(Path::new("/work/api")), one, "stable for a given module");
    }

    #[test]
    fn only_java_projects_are_considered() {
        let temp = tempfile::tempdir().unwrap();
        let plain = temp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!looks_java(&plain), "a project without Java is left alone");

        let maven = temp.path().join("maven");
        std::fs::create_dir_all(maven.join("src/main/java")).unwrap();
        assert!(looks_java(&maven), "the Maven layout is enough");

        let gradle = temp.path().join("gradle");
        std::fs::create_dir_all(&gradle).unwrap();
        std::fs::write(gradle.join("build.gradle.kts"), "").unwrap();
        assert!(looks_java(&gradle), "a build file is enough");

        let loose = temp.path().join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        std::fs::write(loose.join("Main.java"), "class Main {}").unwrap();
        assert!(looks_java(&loose), "a Java file in the root is enough");
    }

    #[test]
    fn health_states_are_lowercase_ids() {
        for (health, expected) in [
            (Health::Starting, "starting"),
            (Health::Healthy, "healthy"),
            (Health::Degraded, "degraded"),
            (Health::Suspect, "suspect"),
            (Health::Corrupt, "corrupt"),
            (Health::Down, "down"),
        ] {
            let mapped = JavaShadowHealth::of(health);
            assert_eq!(mapped.state, expected);
            assert_eq!(mapped.label, health.label());
            assert_eq!(mapped.offers_restart, health.offers_restart());
        }
    }
}
