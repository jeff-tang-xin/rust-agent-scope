//! Class names declared in the dependency jars of the Maven / Gradle caches,
//! for Go to Class over library code. Only names are listed here; reading an
//! entry and its sources jar is `ide-lsp`'s `library_source` (`jar:` URIs).
//!
//! The cache is a JSON file next to the project index: a jar whose `(size,
//! mtime)` is unchanged keeps its class list, so a warm start does not reopen
//! every archive.

use crate::data::char_mask;
use crate::matching::with_matcher;
use ide_core::IpcPath;
use nucleo_matcher::Utf32String;
use parking_lot::RwLock;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Simple-name matches outrank matches that only span the package path.
const SIMPLE_TIER: u32 = 1 << 18;
/// Candidate pool pruning threshold, `limit * 8 + 64`.
fn pool(limit: usize) -> usize {
    limit * 8 + 64
}

/// One class declared in a dependency jar.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct JarClassMatch {
    /// Fully qualified: `com.foo.OrderController`.
    pub name: String,
    /// Last segment of `name`.
    pub simple: String,
    /// Everything before the simple name (`com.foo`); empty in the default package.
    pub package: String,
    /// The jar the class is in.
    pub jar: IpcPath,
    /// Entry path inside the jar: `com/foo/OrderController.class`. A `jar:`
    /// URI built from `jar` and `entry` opens the source via the artifact's
    /// sources jar when one is cached.
    pub entry: String,
    pub score: u32,
    /// Char indices of the query match inside `simple`, for highlighting.
    pub indices: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct JarIndexStatus {
    pub jars: u32,
    pub classes: u32,
    pub indexing: bool,
}

struct ClassEntry {
    /// As declared: `com.foo.OrderController` (inner classes are skipped).
    name: String,
    /// Last segment of `name`.
    simple: String,
    /// `name` lowercased.
    lower: String,
    mask: u64,
}

impl ClassEntry {
    fn new(name: String) -> Self {
        let simple = name.rsplit('.').next().unwrap_or(&name).to_owned();
        let lower = name.to_lowercase();
        let mask = char_mask(&lower);
        Self { name, simple, lower, mask }
    }
}

struct JarRecord {
    path: PathBuf,
    /// `(mtime seconds, size)` of the jar when its classes were read.
    stamp: (u64, u64),
    classes: Arc<Vec<ClassEntry>>,
}

impl Clone for JarRecord {
    fn clone(&self) -> Self {
        Self { path: self.path.clone(), stamp: self.stamp, classes: self.classes.clone() }
    }
}

struct Shared {
    jars: RwLock<Vec<JarRecord>>,
    indexing: AtomicBool,
}

/// Class names of the jars found under `roots` (a Maven or Gradle cache
/// folder), cached in `cache_file` between runs.
pub struct JarClassIndex {
    cache_file: PathBuf,
    roots: Vec<PathBuf>,
    shared: Arc<Shared>,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    jars: Vec<CachedJar>,
}

#[derive(Serialize, Deserialize)]
struct CachedJar {
    path: String,
    mtime: u64,
    size: u64,
    classes: Vec<String>,
}

const CACHE_VERSION: u32 = 1;

impl JarClassIndex {
    /// Reads the cache at `cache_file`; nothing is scanned.
    pub fn new(cache_file: PathBuf, roots: Vec<PathBuf>) -> Arc<Self> {
        let jars = load(&cache_file);
        Arc::new(Self {
            cache_file,
            roots,
            shared: Arc::new(Shared { jars: RwLock::new(jars), indexing: AtomicBool::new(false) }),
        })
    }

    /// Reads the cache and scans `roots` in the background.
    pub fn open(cache_file: PathBuf, roots: Vec<PathBuf>) -> Arc<Self> {
        let index = Self::new(cache_file, roots);
        let background = index.clone();
        let spawned = std::thread::Builder::new().name("oxidea-jar-index".into()).spawn(move || background.index());
        if let Err(e) = spawned {
            tracing::warn!("jar index: cannot start the scan thread: {e}");
        }
        index
    }

    /// Scans `roots` and replaces the class list. Jars whose `(size, mtime)`
    /// did not change keep their previous list, so this stays cheap when
    /// nothing new was downloaded. Returns whether anything changed.
    pub fn index(&self) -> bool {
        if self.shared.indexing.swap(true, Ordering::AcqRel) {
            return false;
        }
        let started = std::time::Instant::now();
        let previous: HashMap<PathBuf, JarRecord> = {
            let jars = self.shared.jars.read();
            jars.iter().map(|r| (r.path.clone(), r.clone())).collect()
        };
        let records = scan(&self.roots, &previous);
        let (jars, classes) = (records.len(), records.iter().map(|r| r.classes.len()).sum::<usize>());
        let changed = {
            let old = self.shared.jars.read();
            old.len() != jars || old.iter().zip(records.iter()).any(|(a, b)| a.path != b.path || a.stamp != b.stamp)
        };
        *self.shared.jars.write() = records;
        if changed {
            self.save();
        }
        self.shared.indexing.store(false, Ordering::Release);
        tracing::info!("jar index: {jars} jars, {classes} classes in {:?} (changed: {changed})", started.elapsed());
        changed
    }

    fn save(&self) {
        let cache = {
            let jars = self.shared.jars.read();
            CacheFile {
                version: CACHE_VERSION,
                jars: jars
                    .iter()
                    .map(|r| CachedJar {
                        path: ide_core::ipc_path::to_ipc(&r.path),
                        mtime: r.stamp.0,
                        size: r.stamp.1,
                        classes: r.classes.iter().map(|c| c.name.clone()).collect(),
                    })
                    .collect(),
            }
        };
        let Ok(json) = serde_json::to_vec(&cache) else { return };
        if let Some(dir) = self.cache_file.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            tracing::warn!("jar index cache {}: {e}", dir.display());
            return;
        }
        if let Err(e) = std::fs::write(&self.cache_file, json) {
            tracing::warn!("jar index cache {}: {e}", self.cache_file.display());
        }
    }

    pub fn status(&self) -> JarIndexStatus {
        let jars = self.shared.jars.read();
        JarIndexStatus {
            jars: jars.len() as u32,
            classes: jars.iter().map(|r| r.classes.len() as u32).sum(),
            indexing: self.shared.indexing.load(Ordering::Acquire),
        }
    }

    /// Classes whose name fuzzy-matches `query` (CamelHumps: `OCo` finds
    /// `OrderController`), best first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<JarClassMatch> {
        let q: String = query.trim().chars().filter(|c| !c.is_whitespace()).collect();
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let lower = q.to_lowercase();
        let needle = Utf32String::from(lower.as_str());
        let query_mask = char_mask(&lower);
        let jars = self.shared.jars.read();
        let keep = pool(limit);
        // (score, jar index, class index, matched text is the simple name)
        let mut cands: Vec<(u32, u32, u32, bool)> = Vec::new();
        let mut buf = Vec::new();
        with_matcher(|m| {
            for (ji, jar) in jars.iter().enumerate() {
                for (ci, class) in jar.classes.iter().enumerate() {
                    if class.mask & query_mask != query_mask {
                        continue;
                    }
                    let simple =
                        m.fuzzy_match(nucleo_matcher::Utf32Str::new(&class.simple, &mut buf), needle.slice(..));
                    let full = m.fuzzy_match(nucleo_matcher::Utf32Str::new(&class.lower, &mut buf), needle.slice(..));
                    let (score, on_simple) = match (simple.map(u32::from), full.map(u32::from)) {
                        (Some(a), Some(b)) => (a.saturating_add(SIMPLE_TIER).max(b), true),
                        (Some(a), None) => (a.saturating_add(SIMPLE_TIER), true),
                        (None, Some(b)) => (b, false),
                        (None, None) => continue,
                    };
                    cands.push((score, ji as u32, ci as u32, on_simple));
                }
                if cands.len() > keep * 2 {
                    cands.select_nth_unstable_by(keep, |a, b| b.0.cmp(&a.0));
                    cands.truncate(keep);
                }
            }
        });
        cands.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| {
                    jars[a.1 as usize].classes[a.2 as usize]
                        .name
                        .len()
                        .cmp(&jars[b.1 as usize].classes[b.2 as usize].name.len())
                })
                .then_with(|| {
                    jars[a.1 as usize].classes[a.2 as usize].name.cmp(&jars[b.1 as usize].classes[b.2 as usize].name)
                })
        });
        cands.truncate(limit);
        let mut out = Vec::new();
        with_matcher(|m| {
            for (score, ji, ci, on_simple) in cands {
                let class = &jars[ji as usize].classes[ci as usize];
                let hay = if on_simple { &class.simple } else { &class.name };
                let mut indices = Vec::new();
                m.fuzzy_indices(nucleo_matcher::Utf32Str::new(hay, &mut buf), needle.slice(..), &mut indices);
                indices.sort_unstable();
                indices.dedup();
                if !on_simple {
                    // A package-path match lies left of the simple name; keep the
                    // part that a name-row display can highlight.
                    let offset = class.name.chars().count() - class.simple.chars().count();
                    indices.retain(|&i| i as usize >= offset);
                    indices.iter_mut().for_each(|i| *i -= offset as u32);
                }
                let package = match class.name.len() - class.simple.len() {
                    0 => String::new(),
                    n => class.name[..n - 1].to_owned(),
                };
                out.push(JarClassMatch {
                    name: class.name.clone(),
                    simple: class.simple.clone(),
                    package,
                    jar: jars[ji as usize].path.clone().into(),
                    entry: format!("{}.class", class.name.replace('.', "/")),
                    score,
                    indices,
                });
            }
        });
        out
    }
}

fn load(cache_file: &Path) -> Vec<JarRecord> {
    let Ok(text) = std::fs::read_to_string(cache_file) else { return Vec::new() };
    let Ok(cache) = serde_json::from_str::<CacheFile>(&text) else { return Vec::new() };
    if cache.version != CACHE_VERSION {
        return Vec::new();
    }
    cache
        .jars
        .into_iter()
        .map(|j| JarRecord {
            path: PathBuf::from(j.path),
            stamp: (j.mtime, j.size),
            classes: Arc::new(j.classes.into_iter().map(ClassEntry::new).collect()),
        })
        .collect()
}

fn scan(roots: &[PathBuf], previous: &HashMap<PathBuf, JarRecord>) -> Vec<JarRecord> {
    let mut jars: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let walker = ignore::WalkBuilder::new(root)
            .hidden(false)
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .build();
        for entry in walker.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|e| e == "jar") {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.ends_with("-sources.jar") || name.ends_with("-javadoc.jar") {
                continue;
            }
            jars.push(path.to_owned());
        }
    }
    jars.par_iter()
        .filter_map(|path| {
            let stamp = stamp_of(path)?;
            if let Some(old) = previous.get(path)
                && old.stamp == stamp
            {
                return Some(old.clone());
            }
            read_jar(path, stamp)
        })
        .collect()
}

fn stamp_of(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some((mtime, meta.len()))
}

fn read_jar(path: &Path, stamp: (u64, u64)) -> Option<JarRecord> {
    let file = std::fs::File::open(path).ok()?;
    let zip = zip::ZipArchive::new(file).ok()?;
    let mut classes = Vec::new();
    let names: Vec<String> = zip.file_names().filter_map(|n| n.ok()).map(|n| n.into_owned()).collect();
    for name in &names {
        let Some(class) = name.strip_suffix(".class") else { continue };
        if name.starts_with("META-INF/") || class.contains('$') {
            continue;
        }
        if class.ends_with("module-info") || class.ends_with("package-info") {
            continue;
        }
        classes.push(ClassEntry::new(class.replace('/', ".")));
    }
    (!classes.is_empty()).then(|| JarRecord { path: path.to_owned(), stamp, classes: Arc::new(classes) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A jar with the given entry names (nothing is written inside them).
    fn jar(path: &Path, entries: &[&str]) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for name in entries {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"x").unwrap();
        }
        zip.finish().unwrap();
    }

    fn fixture() -> (tempfile::TempDir, Arc<JarClassIndex>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("repo/com/example")).unwrap();
        jar(
            &dir.path().join("repo/com/example/demo-1.0.jar"),
            &[
                "com/example/OrderController.class",
                "com/example/Order.class",
                "com/example/OrderService.class",
                "com/example/Order$Inner.class",
                "com/example/package-info.class",
                "META-INF/versions/x.class",
            ],
        );
        jar(
            &dir.path().join("repo/com/example/demo-1.0-sources.jar"),
            &["com/example/OrderController.java", "com/example/Order.java"],
        );
        let index = JarClassIndex::new(dir.path().join("cache/jar-index.json"), vec![dir.path().join("repo")]);
        (dir, index)
    }

    #[test]
    fn scans_jars_and_skips_non_classes() {
        let (_dir, index) = fixture();
        index.index();
        let status = index.status();
        assert_eq!(status.jars, 1, "sources jars and jars without classes are skipped");
        assert_eq!(status.classes, 3, "inner, package-info and META-INF entries are skipped");
        assert!(!status.indexing);
    }

    #[test]
    fn search_finds_camel_humps_on_simple_names() {
        let (_dir, index) = fixture();
        index.index();
        let by_hump = index.search("OCo", 10);
        assert_eq!(by_hump[0].name, "com.example.OrderController");
        assert_eq!(by_hump[0].entry, "com/example/OrderController.class");
        let by_prefix = index.search("orderse", 10);
        assert_eq!(by_prefix[0].name, "com.example.OrderService");
        // The package path also matches, ranked after simple names.
        let by_package = index.search("com.example", 10);
        assert_eq!(by_package.len(), 3);
    }

    #[test]
    fn search_highlights_the_matched_characters() {
        let (_dir, index) = fixture();
        index.index();
        let m = index.search("OCo", 3).remove(0);
        let chars: Vec<char> = m.simple.chars().collect();
        let matched: String = m.indices.iter().filter_map(|&i| chars.get(i as usize).copied()).collect();
        assert_eq!(matched.to_lowercase(), "oco");
    }

    #[test]
    fn cache_round_trips_without_rescanning() {
        let (dir, index) = fixture();
        index.index();
        let cache = dir.path().join("cache/jar-index.json");
        assert!(cache.is_file());
        let reopened = JarClassIndex::new(cache, vec![dir.path().join("repo")]);
        let status = reopened.status();
        assert_eq!((status.jars, status.classes), (1, 3));
        assert_eq!(reopened.search("OCo", 1)[0].name, "com.example.OrderController");
    }

    #[test]
    fn second_scan_reuses_unchanged_jars() {
        let (_dir, index) = fixture();
        assert!(index.index(), "the first scan finds the new jar");
        assert!(!index.index(), "an unchanged jar keeps its class list");
        assert_eq!(index.status().classes, 3);
    }
}
