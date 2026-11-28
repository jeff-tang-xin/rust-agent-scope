use super::doc::blocking;
use crate::Host;
use crate::Project;
use crate::rpc::Dispatcher;
use ide_core::{CancellationToken, DocId, IdeResult, IpcPath, Location, OutlineItem, Pos, Range};
use ide_index::{ExtensionCount, FileMatch, IndexStatus, SymbolFilter, SymbolMatch};
use ide_language::{FileReference, WebReference};
use ide_syntax::{Locals, Snapshot};
use ide_workspace::file_refs::{self, PathCompletion};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::path::PathBuf;

/// A web reference no language server resolves and where it points: `class="card"` →
/// `.card` selectors, `id` → `#id` selectors, `href="#top"` → the element, `var(--x)` →
/// `--x:` declarations.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct WebGoto {
    pub reference: WebReference,
    pub targets: Vec<Location>,
}

const MAX_WEB_TARGETS: usize = 200;

/// The project root and its resource roots (served at `/`), for file references.
fn reference_roots(project: &Project) -> (PathBuf, Vec<PathBuf>) {
    let resources = project.roots().resource_dirs().iter().map(|d| project.root.join(d)).collect();
    (project.root.clone(), resources)
}

pub fn index_status(host: &Host, window: &str) -> IdeResult<IndexStatus> {
    Ok(host.project(window)?.index.status())
}

/// The project's file extensions, most common first.
pub fn index_file_extensions(host: &Host, window: &str) -> IdeResult<Vec<ExtensionCount>> {
    Ok(host.project(window)?.index.file_extensions())
}

pub fn find_files(host: &Host, window: &str, query: String, limit: u32) -> IdeResult<Vec<FileMatch>> {
    Ok(host.project(window)?.index.find_files(&query, limit as usize))
}

pub fn find_dirs(host: &Host, window: &str, query: String, limit: u32) -> IdeResult<Vec<FileMatch>> {
    Ok(host.project(window)?.index.find_dirs(&query, limit as usize))
}

pub fn find_symbols(
    host: &Host,
    window: &str,
    query: String,
    filter: SymbolFilter,
    limit: u32,
) -> IdeResult<Vec<SymbolMatch>> {
    Ok(host.project(window)?.index.find_symbols(&query, filter, limit as usize))
}

/// Classes declared in the dependency jars of the Maven / Gradle caches: Go to
/// Class over library code. `jar` + `entry` build the `jar:` URI that opens
/// their source (or the class itself) through the language server.
pub fn jar_symbols(
    host: &Host,
    window: &str,
    query: String,
    limit: u32,
) -> IdeResult<Vec<ide_index::JarClassMatch>> {
    Ok(host.project(window)?.jars.search(&query, limit as usize))
}

pub fn mark_recent(host: &Host, window: &str, path: PathBuf) -> IdeResult<()> {
    host.project(window)?.index.mark_recent(&path);
    Ok(())
}

pub fn remove_recent(host: &Host, window: &str, path: PathBuf) -> IdeResult<()> {
    host.project(window)?.index.remove_recent(&path);
    Ok(())
}

/// Recently opened files, most recent first (⌘E).
pub fn recent_files(host: &Host, window: &str) -> IdeResult<Vec<ide_core::IpcPath>> {
    Ok(host.project(window)?.index.recent_files().into_iter().map(Into::into).collect())
}

/// The web reference at `pos` of `doc` and its targets; `None` when there is no reference.
pub async fn web_goto(host: &Host, window: &str, doc: DocId, pos: Pos) -> IdeResult<Option<WebGoto>> {
    let project = host.project(window)?;
    let syntax = host.syntax();
    blocking(move || {
        let snap = project.documents.snapshot(doc)?;
        if snap.large {
            return Ok(None);
        }
        let Some(reference) = syntax.web_reference_at(&snap.language, &snap.text, pos) else { return Ok(None) };
        let here = |range| Location { path: snap.path.clone(), range, uri: None };
        let targets = match reference.symbol() {
            None => syntax.web_anchors(&snap.language, &snap.text, &reference.name).into_iter().map(here).collect(),
            Some((name, kind)) => {
                // The open document from its (possibly unsaved) text, other files from the index.
                let mut targets: Vec<Location> = syntax
                    .web_definitions(&snap.language, &snap.text)
                    .into_iter()
                    .filter(|t| t.name == name && t.kind == kind)
                    .map(|t| here(t.range))
                    .collect();
                targets.extend(
                    project
                        .index
                        .symbols_named(&name, Some(kind), MAX_WEB_TARGETS)
                        .into_iter()
                        .filter(|m| *m.path != *snap.path)
                        .map(|m| Location { path: m.path, range: m.range, uri: None }),
                );
                targets
            }
        };
        Ok(Some(WebGoto { reference, targets }))
    })
    .await
}

/// The existing file or directory a path written in `from` names (`href`, `url()`, a string literal).
pub async fn fs_resolve_reference(
    host: &Host,
    window: &str,
    from: IpcPath,
    value: String,
) -> IdeResult<Option<IpcPath>> {
    let project = host.project(window).ok();
    blocking(move || {
        let (root, resources) = project.as_deref().map(reference_roots).unzip();
        let resources = resources.unwrap_or_default();
        Ok(file_refs::resolve(&value, &from, root.as_deref(), &resources).map(Into::into))
    })
    .await
}

/// Files and folders that continue `prefix`, a path being typed in `from`.
pub async fn path_completions(
    host: &Host,
    window: &str,
    from: IpcPath,
    prefix: String,
) -> IdeResult<Vec<PathCompletion>> {
    let project = host.project(window).ok();
    blocking(move || {
        let (root, resources) = project.as_deref().map(reference_roots).unzip();
        let resources = resources.unwrap_or_default();
        Ok(file_refs::complete(&prefix, &from, root.as_deref(), &resources))
    })
    .await
}

/// Paths in an HTML document or stylesheet that name no existing file.
pub async fn web_unresolved_references(host: &Host, window: &str, doc: DocId) -> IdeResult<Vec<FileReference>> {
    let project = host.project(window)?;
    let syntax = host.syntax();
    blocking(move || {
        let snap = project.documents.snapshot(doc)?;
        if snap.large {
            return Ok(Vec::new());
        }
        let (root, resources) = reference_roots(&project);
        Ok(syntax
            .web_file_references(&snap.language, &snap.text)
            .into_iter()
            .filter(|r| {
                file_refs::is_file_reference(&r.value)
                    && !file_refs::path_part(&r.value).is_empty()
                    && file_refs::resolve(&r.value, &snap.path, Some(&root), &resources).is_none()
            })
            .collect())
    })
    .await
}

/// Local (no language server) go-to-definition: the declaration of the identifier
/// at `pos` resolved from the document itself — scope analysis first, then the
/// file's own declarations, then the project index and only when that answer is
/// unambiguous. `None` when nothing local is certain: `lsp_goto` then falls back
/// to the language server, so the fast path never trades correctness for speed.
///
/// Java only for now; `OXIDEA_JAVA_LOCAL_GOTO=0` turns the fast path off.
pub async fn local_definition(host: &Host, window: &str, doc: DocId, pos: Pos) -> IdeResult<Option<Vec<Location>>> {
    let project = host.project(window)?;
    blocking(move || local_definition_at(&project, doc, pos)).await
}

fn local_definition_at(project: &Project, doc: DocId, pos: Pos) -> IdeResult<Option<Vec<Location>>> {
    if !java_local_goto_enabled() {
        return Ok(None);
    }
    let snap = project.documents.text_snapshot(doc)?;
    if snap.large || snap.language.as_str() != "java" {
        return Ok(None);
    }
    let (path, _version) = project.documents.identity(doc)?;
    let cancel = CancellationToken::new();
    let s = Snapshot::doc(doc, snap.version, &snap.language, &snap.text);
    let name = match project.structure.locals(&s, pos, &cancel) {
        // A local variable's declaration is exact: nothing to disambiguate.
        Ok(Locals::Local { symbol }) => return Ok(Some(vec![Location::file(path, symbol.definition)])),
        Ok(Locals::NotLocal { name, .. }) => name,
        // No identifier under the caret, or no scope analysis for the language.
        _ => return Ok(None),
    };
    // The file's own declarations: a member or type spelled this way in the
    // document is what a language server would resolve to.
    let mut found = Vec::new();
    collect_named(&project.syntax.outline(doc, &snap.language, snap.version, &snap.text), &name, &mut found);
    if !found.is_empty() {
        return Ok(Some(found.into_iter().map(|range| Location::file(path.clone(), range)).collect()));
    }
    // Then the project index, only for a unique type declaration (same package
    // wins over other packages when it is the only candidate there).
    let current_dir = relative_dir(&project.root, &path);
    Ok(pick_unique_type(&project.index.find_symbols(&name, SymbolFilter::Types, 50), &name, current_dir.as_deref())
        .map(|m| vec![Location::file(m.path.to_path_buf(), m.range)]))
}

/// Type declarations spelled exactly `name`, with the selection range (the name
/// itself) so a jump lands on the identifier, not the whole declaration.
///
/// Types only: a bare member name (`foo()` in Java is a member position) may
/// denote another class's method, so methods and fields are left to the
/// language server — the fast path must never jump to the wrong declaration.
fn collect_named(items: &[OutlineItem], name: &str, out: &mut Vec<Range>) {
    for item in items {
        if item.name == name && item.kind.is_type_like() {
            out.push(item.selection_range);
        }
        collect_named(&item.children, name, out);
    }
}

/// Directory of a `rel_path` as displayed by the index (`src/main/java/com/foo`),
/// normalized to `/` so the comparison ignores the platform separator.
fn rel_dir_of(rel_path: &str) -> Option<String> {
    let normalized = rel_path.replace('\\', "/");
    normalized.rsplit_once('/').map(|(dir, _)| dir.to_owned())
}

/// The document's own package directory, relative to the project root.
fn relative_dir(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let dir = rel.parent()?.to_string_lossy().replace('\\', "/");
    (!dir.is_empty()).then_some(dir)
}

/// A unique exact-name type among `matches`: one candidate in the document's own
/// package wins over candidates elsewhere; several candidates in the same
/// package or several across other packages are ambiguous (`None`).
fn pick_unique_type<'a>(matches: &'a [SymbolMatch], name: &str, current_dir: Option<&str>) -> Option<&'a SymbolMatch> {
    let exact: Vec<&SymbolMatch> = matches.iter().filter(|m| m.name == name).collect();
    if exact.is_empty() {
        return None;
    }
    let same: Vec<&SymbolMatch> = matches
        .iter()
        .filter(|m| m.name == name && current_dir.is_some_and(|dir| rel_dir_of(&m.rel_path).as_deref() == Some(dir)))
        .collect();
    match (same.len(), exact.len()) {
        (1, _) => Some(same[0]),
        (0, 1) => Some(exact[0]),
        _ => None,
    }
}

fn java_local_goto_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("OXIDEA_JAVA_LOCAL_GOTO").map_or(true, |v| v != "0"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_core::SymbolKind;

    fn matched(name: &str, rel_path: &str) -> SymbolMatch {
        SymbolMatch {
            name: name.to_owned(),
            kind: SymbolKind::Class,
            container: None,
            path: IpcPath::from(std::path::PathBuf::from(rel_path)),
            rel_path: rel_path.to_owned(),
            range: Range::default(),
            score: 0,
            indices: Vec::new(),
        }
    }

    #[test]
    fn unique_type_across_packages_wins() {
        let matches = vec![matched("Order", "src/main/java/com/shop/Order.java")];
        let picked = pick_unique_type(&matches, "Order", Some("src/main/java/com/shop"));
        assert_eq!(picked.map(|m| m.rel_path.as_str()), Some("src/main/java/com/shop/Order.java"));
    }

    #[test]
    fn same_package_wins_over_other_packages() {
        let matches = vec![
            matched("Order", "src/main/java/com/shop/Order.java"),
            matched("Order", "src/main/java/com/shop/api/Order.java"),
        ];
        let picked = pick_unique_type(&matches, "Order", Some("src/main/java/com/shop"));
        assert_eq!(picked.map(|m| m.rel_path.as_str()), Some("src/main/java/com/shop/Order.java"));
    }

    #[test]
    fn ambiguous_across_packages_is_rejected() {
        let matches = vec![
            matched("Order", "src/main/java/com/shop/Order.java"),
            matched("Order", "src/main/java/com/shop/api/Order.java"),
        ];
        assert!(pick_unique_type(&matches, "Order", Some("src/main/java/com/other")).is_none());
    }

    #[test]
    fn editor_in_subpackage_prefers_its_own_directory() {
        let matches = vec![
            matched("Order", "src/main/java/com/shop/Order.java"),
            matched("Order", "src/main/java/com/shop/dto/Order.java"),
        ];
        let picked = pick_unique_type(&matches, "Order", Some("src/main/java/com/shop/dto"));
        assert_eq!(picked.map(|m| m.rel_path.as_str()), Some("src/main/java/com/shop/dto/Order.java"));
    }

    #[test]
    fn inexact_names_never_match() {
        let matches = vec![matched("Order", "src/main/java/com/shop/Order.java")];
        assert!(pick_unique_type(&matches, "order", Some("src/main/java/com/shop")).is_none());
    }

    #[test]
    fn windows_separators_compare_as_slashes() {
        let matches = vec![matched("Order", "src\\main\\java\\com\\shop\\Order.java")];
        let picked = pick_unique_type(&matches, "Order", Some("src/main/java/com/shop"));
        assert!(picked.is_some());
    }
}

/// Commands of this module the remote server answers.
pub(crate) fn register(d: &mut Dispatcher) {
    d.add("index_status", |c| async move { index_status(&c.host, &c.window) });
    d.add("index_file_extensions", |c| async move { index_file_extensions(&c.host, &c.window) });
    d.add("find_files", |c| async move { find_files(&c.host, &c.window, c.arg("query")?, c.arg("limit")?) });
    d.add("find_dirs", |c| async move { find_dirs(&c.host, &c.window, c.arg("query")?, c.arg("limit")?) });
    d.add("find_symbols", |c| async move {
        find_symbols(&c.host, &c.window, c.arg("query")?, c.arg("filter")?, c.arg("limit")?)
    });
    d.add("jar_symbols", |c| async move { jar_symbols(&c.host, &c.window, c.arg("query")?, c.arg("limit")?) });
    d.add("mark_recent", |c| async move { mark_recent(&c.host, &c.window, c.arg("path")?) });
    d.add("remove_recent", |c| async move { remove_recent(&c.host, &c.window, c.arg("path")?) });
    d.add("recent_files", |c| async move { recent_files(&c.host, &c.window) });
    d.add("web_goto", |c| async move { web_goto(&c.host, &c.window, c.arg("doc")?, c.arg("pos")?).await });
    d.add("fs_resolve_reference", |c| async move {
        fs_resolve_reference(&c.host, &c.window, c.arg("from")?, c.arg("value")?).await
    });
    d.add("path_completions", |c| async move {
        path_completions(&c.host, &c.window, c.arg("from")?, c.arg("prefix")?).await
    });
    d.add("web_unresolved_references", |c| async move {
        web_unresolved_references(&c.host, &c.window, c.arg("doc")?).await
    });
}
