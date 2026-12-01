//! Classpath cache: the shadow compiler and the outline must not wait for
//! jdtls on a cold start.
//!
//! One JSON file per project, keyed by an *epoch* that changes whenever the
//! import configuration or the project's JDK changes. Every entry is also
//! checked for existence on load, so a deleted jar or a moved JDK falls back
//! to asking jdtls instead of compiling against ghosts.

use ide_core::{IdeError, IdeResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Classpath as resolved from jdtls, plus the JDK that goes with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedClasspath {
    /// The epoch this classpath was resolved under.
    pub epoch: String,
    /// Project classpath entries, in jdtls order.
    #[serde(default)]
    pub class_paths: Vec<PathBuf>,
    #[serde(default)]
    pub source_paths: Vec<PathBuf>,
    #[serde(default)]
    pub java_home: Option<PathBuf>,
}

impl CachedClasspath {
    /// Usable while the epoch matches and every entry still exists.
    pub fn is_valid(&self, epoch: &str) -> bool {
        self.epoch == epoch
            && self.class_paths.iter().all(|path| path.exists())
            && self.source_paths.iter().all(|path| path.exists())
            && self.java_home.as_ref().is_none_or(|home| home.is_dir())
    }
}

/// On-disk cache for one project. Cloning is cheap (a path + an in-process
/// generation counter whose bump invalidates other readers on the next load).
#[derive(Clone, Debug)]
pub struct ClasspathCache {
    file: PathBuf,
    generation: std::sync::Arc<Mutex<u64>>,
}

impl ClasspathCache {
    /// `cache_dir` is the project's index directory (`<root>/.oxidea/index` or
    /// the per-project app data directory — the caller decides, as the
    /// `ProjectIndex` already does).
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { file: cache_dir.join("java-classpath.json"), generation: std::sync::Arc::new(Mutex::new(0)) }
    }

    /// Bumped when `java.project.updateProjectConfigs` finishes; older
    /// entries fail `is_valid` and are re-resolved.
    pub fn bump(&self) {
        if let Ok(mut generation) = self.generation.lock() {
            *generation = generation.saturating_add(1);
        }
    }

    /// The epoch for this process's current generation and the JDK home on
    /// disk (its `release` file stands in for the JDK version).
    pub fn epoch(&self, java_home: Option<&Path>) -> String {
        let generation = self.generation.lock().map(|g| *g).unwrap_or(0);
        format!("{generation}:{}", java_stamp(java_home))
    }

    /// Reads the cache; `None` when absent, unreadable or stale.
    pub fn load(&self, epoch: &str) -> Option<CachedClasspath> {
        let text = std::fs::read_to_string(&self.file).ok()?;
        let cached: CachedClasspath = serde_json::from_str(&text).ok()?;
        cached.is_valid(epoch).then_some(cached)
    }

    /// Writes the cache atomically (`write` + rename), so a crash never
    /// leaves a half-written JSON behind.
    pub fn store(&self, cached: &CachedClasspath) -> IdeResult<()> {
        let dir = self.file.parent().filter(|dir| !dir.as_os_str().is_empty());
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir)
                .map_err(|e| IdeError::internal(format!("classpath cache: cannot create {}: {e}", dir.display())))?;
        }
        let text = serde_json::to_string_pretty(cached)
            .map_err(|e| IdeError::internal(format!("classpath cache: cannot serialize: {e}")))?;
        let temp = self.file.with_extension("json.tmp");
        std::fs::write(&temp, text)
            .map_err(|e| IdeError::internal(format!("classpath cache: cannot write {}: {e}", temp.display())))?;
        std::fs::rename(&temp, &self.file)
            .map_err(|e| IdeError::internal(format!("classpath cache: cannot replace {}: {e}", self.file.display())))
    }

    /// Removes the cached file (e.g. when the project is removed).
    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// `<home path>:<release mtime>`; enough to notice a JDK switch, and free
/// (the `release` file ships with every JDK, `bin/java` alone does not
/// identify a version).
fn java_stamp(java_home: Option<&Path>) -> String {
    let Some(home) = java_home else {
        return "none".into();
    };
    let release = home.join("release");
    let mtime = std::fs::metadata(&release)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|stamp| stamp.as_millis())
        .unwrap_or(0);
    format!("{}:{mtime}", home.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(epoch: &str, dir: &Path) -> CachedClasspath {
        CachedClasspath {
            epoch: epoch.into(),
            class_paths: vec![dir.join("classes")],
            source_paths: vec![dir.join("src")],
            java_home: None,
        }
    }

    #[test]
    fn round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ClasspathCache::new(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("classes")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let epoch = cache.epoch(None);
        cache.store(&cached(&epoch, dir.path())).unwrap();
        let loaded = cache.load(&epoch).expect("valid entry");
        assert_eq!(loaded, cached(&epoch, dir.path()));
        assert!(cache.load("other").is_none());
    }

    #[test]
    fn missing_entries_invalidate_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ClasspathCache::new(dir.path().to_path_buf());
        let epoch = cache.epoch(None);
        let entry = cached(&epoch, dir.path());
        assert!(!entry.is_valid(&epoch), "no classes/src dir exists yet");
        cache.store(&entry).unwrap();
        assert!(cache.load(&epoch).is_none());
    }

    #[test]
    fn bump_invalidates_previous_epochs() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ClasspathCache::new(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("classes")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let before = cache.epoch(None);
        cache.store(&cached(&before, dir.path())).unwrap();
        cache.bump();
        // Callers pass the *current* epoch; a stored older one must not load.
        let after = cache.epoch(None);
        assert_ne!(before, after);
        assert!(cache.load(&after).is_none());
    }

    #[test]
    fn jdk_stamp_names_the_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("jdk");
        assert_eq!(java_stamp(None), "none");
        let stamp = java_stamp(Some(&home));
        assert!(stamp.starts_with(&home.display().to_string()), "{stamp}");
        assert!(stamp.ends_with(":0"), "no release file, zero mtime: {stamp}");
    }
}
