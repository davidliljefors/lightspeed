//! Minimal Language Server: JSON-RPC over stdio with `Content-Length` framing.
//!
//! [`Server::handle`] is a pure message -> responses function, so the whole
//! protocol can be driven in-process by tests; [`Server::run`] wires it to
//! stdio, a file watcher and an idle timer.
//!
//! Edits are applied lazily: `didChange` only records the new buffer, and the
//! index is patched (one file, then an O(symbols) flush) right before the next
//! request or when the client goes idle. Position-based "go to" requests don't
//! wait for that: they are answered from the index as it is and mapped through
//! the edit (see `stale`).
//!
//! Layout: `transport` (framing), `position` (URIs, UTF-16), `session` (the loop,
//! background indexing, watcher), `router` (method table), `handlers/` (one file per
//! feature), `convert` (index data -> LSP JSON), `stale` (buffers ahead of the index).

mod convert;
mod handlers;
mod position;
mod router;
mod session;
mod stale;
#[cfg(test)]
mod tests;
mod transport;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use hashbrown::HashSet;
use serde_json::Value;

use crate::diagnostics::DiagnosticsMode;
use crate::workspace::index::{Index, Progress};
use crate::pp::vfs::path_key;
use crate::query::{DiskText, Text, TextSource, identifier_at};
use crate::base::source::LineIndex;

pub use position::{offset_to_position, path_to_uri, position_to_offset, uri_to_path};
pub use transport::{read_frame, serve_stdio, write_frame};

const PROGRESS_TOKEN: &str = "lightspeed/index";
/// Minimum compile-database TU count before building a quick partial index for open files.
const PARTIAL_MIN_TUS: usize = 32;

pub enum Msg {
    Rpc(Value),
    Fs(PathBuf),
    /// The file watcher lost events; verify the stored files against the disk.
    Rescan,
    /// The active compile database file changed on disk; diff and incrementally update.
    CdbChanged,
    /// Quick active-file partial index ready while the full workspace build continues.
    PartialIndex(Box<Index>, f64),
    /// Background build finished: the index and how long it took (ms).
    Indexed(Box<Index>, f64),
    Eof,
}

struct Doc {
    path: String,
    /// What the editor holds.
    text: Arc<str>,
    /// The text the index was last built from, once known. Differs from `text` while an edit is pending.
    indexed: Option<Arc<str>>,
    /// Client document version from `didOpen` / `didChange`, if provided.
    version: Option<i64>,
    /// Buffer differs from what the index holds.
    dirty: bool,
    /// 0-based lines edited since open/save (used by `autoReplaceAuto`).
    dirty_lines: rustc_hash::FxHashSet<u32>,
    /// `(line, new_text)` of the last server-emitted `autoReplaceAuto` edit, so its echoed `didChange` does not re-dirty the line.
    last_auto_replace: Option<(u32, String)>,
}

impl Doc {
    fn new(path: String, text: &str, indexed: Option<Arc<str>>, version: Option<i64>) -> Self {
        Self {
            path,
            text: text.into(),
            indexed,
            version,
            dirty: true,
            dirty_lines: rustc_hash::FxHashSet::default(),
            last_auto_replace: None,
        }
    }

    /// The text the index (and so every query) sees.
    fn seen(&self) -> &Arc<str> {
        self.indexed.as_ref().unwrap_or(&self.text)
    }

    /// The index lags behind the buffer.
    fn ahead(&self) -> bool {
        self.indexed.as_ref().is_some_and(|i| !Arc::ptr_eq(i, &self.text))
    }
}

/// Open buffers shadow the disk, as the index last saw them.
struct Overlay<'a>(&'a HashMap<u64, Doc>, Option<&'a Index>);

impl TextSource for Overlay<'_> {
    fn text(&self, path: &str) -> Option<Text> {
        let key = path_key(path);
        match self.0.get(&key) {
            Some(d) => Some(Text::Shared(d.seen().clone())),
            None => match self.1 {
                Some(idx) if idx.overlay.is_deleted_key(key) => None,
                Some(idx) => idx.texts.text(path),
                None => DiskText.text(path),
            },
        }
    }

    fn text_checked(&self, path: &str) -> Option<Text> {
        let key = path_key(path);
        match (self.0.get(&key), self.1) {
            (Some(d), _) => Some(Text::Shared(d.seen().clone())),
            (None, Some(idx)) if idx.overlay.is_deleted_key(key) => None,
            (None, Some(idx)) => idx.texts.text_checked(path),
            (None, None) => DiskText.text(path),
        }
    }
}

/// A file as the editor shows it now, plus how to read positions the index gives for it.
pub(super) struct Now {
    cur: Text,
    li: LineIndex,
    /// Set while the index lags: the indexed text and its relation to `cur`.
    from: Option<(Text, stale::EditMap)>,
}

impl Now {
    /// A range of the indexed text as an LSP range in the current text; `None` when the edit touches it.
    pub(super) fn range(&self, a: u32, b: u32) -> Option<Value> {
        let (a, b) = match &self.from {
            Some((old, em)) => em.old_to_new(old.as_str(), self.cur.as_str(), a, b)?,
            None => (a, b),
        };
        let t = self.cur.as_str();
        let (s, e) = (offset_to_position(t, &self.li, a), offset_to_position(t, &self.li, b));
        Some(serde_json::json!({"start": {"line": s.0, "character": s.1}, "end": {"line": e.0, "character": e.1}}))
    }

    /// The line (0-based) of an offset of the indexed text.
    pub(super) fn line(&self, off: u32) -> Option<u32> {
        self.range(off, off).and_then(|r| r["start"]["line"].as_u64()).map(|l| l as u32)
    }
}

/// What the client told us it can do in `initialize`.
#[derive(Default)]
struct ClientCaps {
    /// `window/workDoneProgress/create`.
    progress: bool,
    /// `workspace/semanticTokens/refresh`.
    token_refresh: bool,
    /// `textDocument.documentSymbol.hierarchicalDocumentSymbolSupport`.
    hierarchical_document_symbol: bool,
    /// `textDocument.definition.linkSupport`.
    definition_link: bool,
    /// `textDocument.declaration.linkSupport`.
    declaration_link: bool,
    /// `textDocument.implementation.linkSupport`.
    implementation_link: bool,
    /// `textDocument.typeDefinition.linkSupport`.
    type_definition_link: bool,
    /// `textDocument.codeAction.dataSupport` && `"edit"` in `resolveSupport.properties`.
    code_action_resolve: bool,
    /// `workspace.workspaceEdit.documentChanges`.
    workspace_edit_document_changes: bool,
    /// `workspace.applyEdit`.
    apply_edit: bool,
    /// `textDocument.inactiveRegionsCapabilities.inactiveRegions`.
    inactive_regions: bool,
}

/// User settings (`initializationOptions` / `didChangeConfiguration`).
struct Settings {
    /// How many overloads signature help lists (`signatureHelp.maxOverloads`).
    max_signatures: usize,
    /// Find-references lists only occurrences proven to be the symbol (`references.certainOnly`);
    /// otherwise unresolved same-named occurrences are included too. Rename is always certain-only.
    certain_only: bool,
    /// Diagnostic publishing mode (`diagnostics`). Defaults to [`DiagnosticsMode::Off`].
    diagnostics: DiagnosticsMode,
    /// Automatically replace `auto` with the deduced concrete type when `;` or Enter is typed on an edited line (`autoReplaceAuto`). Defaults to `false`.
    auto_replace_auto: bool,
}

/// Last full token data sent per open document, for `full/delta`. Behind a mutex
/// because handlers run on `&Server` (and fan out across threads).
#[derive(Default)]
struct SemanticCache {
    docs: std::sync::Mutex<HashMap<u64, (u64, Vec<u32>)>>,
    seq: std::sync::atomic::AtomicU64,
}

impl SemanticCache {
    fn next_id(&self) -> u64 {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }
}

const INCLUDE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
const INCLUDE_CACHE_MAX_DIRS: usize = 512;
const INCLUDE_CACHE_MAX_ENTRIES: usize = 4096;

/// Short-lived cache of directory listings for `#include` path completion.
/// Entries are `(name, is_dir)` sorted with subdirectories before files, then by name.
#[derive(Default)]
pub(in crate::lsp) struct IncludeDirCache {
    dirs: std::sync::Mutex<HashMap<u64, (std::time::Instant, Arc<[(String, bool)]>, bool)>>,
}

impl IncludeDirCache {
    pub(in crate::lsp) fn list(&self, dir: &str) -> (Arc<[(String, bool)]>, bool) {
        self.list_with_limits(dir, INCLUDE_CACHE_TTL, INCLUDE_CACHE_MAX_ENTRIES)
    }

    pub(in crate::lsp) fn list_with_limits(&self, dir: &str, ttl: std::time::Duration, max_entries: usize) -> (Arc<[(String, bool)]>, bool) {
        let key = path_key(dir);
        let now = std::time::Instant::now();
        {
            let cache = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, entries, truncated)) = cache.get(&key)
                && now.saturating_duration_since(*at) < ttl
            {
                return (Arc::clone(entries), *truncated);
            }
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let Ok(name) = ent.file_name().into_string() else { continue };
                if name.starts_with('.') {
                    continue;
                }
                if entries.len() >= max_entries {
                    truncated = true;
                    break;
                }
                let is_dir = match ent.file_type() {
                    Ok(ft) if ft.is_dir() => true,
                    Ok(ft) if ft.is_symlink() => ent.path().is_dir(),
                    _ => false,
                };
                entries.push((name, is_dir));
            }
        }
        // Folders before files, then alphabetically, so per-request limits do not starve subdirectories.
        entries.sort_unstable_by(|a, b| (!a.1).cmp(&!b.1).then_with(|| a.0.cmp(&b.0)));
        let shared: Arc<[(String, bool)]> = entries.into();
        let mut cache = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= INCLUDE_CACHE_MAX_DIRS {
            cache.retain(|_, (at, _, _)| now.saturating_duration_since(*at) < INCLUDE_CACHE_TTL);
            if cache.len() >= INCLUDE_CACHE_MAX_DIRS {
                cache.clear();
            }
        }
        cache.insert(key, (now, Arc::clone(&shared), truncated));
        (shared, truncated)
    }

    pub(in crate::lsp) fn invalidate_dir_of(&self, path: &str) {
        let mut cache = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        cache.remove(&path_key(path));
        if let Some((dir, _)) = path.rsplit_once('/') {
            cache.remove(&path_key(dir));
        }
    }

    pub(in crate::lsp) fn clear(&self) {
        self.dirs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Cancellations seen by the reader thread, so a long request can notice them while it runs.
/// Requests are served one at a time, so only the active one needs a flag; cancels for requests
/// that have not started yet wait in `queued` until the request arrives or the cancel is retired.
#[derive(Default)]
pub(crate) struct CancelState {
    active_cancelled: std::sync::atomic::AtomicBool,
    inner: std::sync::Mutex<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    active: Option<Value>,
    queued: Vec<Value>,
}

impl CancelState {
    fn lock(&self) -> std::sync::MutexGuard<'_, CancelInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reader thread: `$/cancelRequest` for `id`.
    pub(crate) fn cancel(&self, id: Value) {
        let mut inner = self.lock();
        if inner.active.as_ref() == Some(&id) {
            self.active_cancelled.store(true, std::sync::atomic::Ordering::Release);
        } else if !inner.queued.contains(&id) {
            if inner.queued.len() >= 256 {
                inner.queued.remove(0);
            }
            inner.queued.push(id);
        }
    }

    /// Whether `id` was cancelled before it started; consumes the cancel.
    pub(crate) fn take_queued(&self, id: &Value) -> bool {
        let mut inner = self.lock();
        let n = inner.queued.len();
        inner.queued.retain(|x| x != id);
        inner.queued.len() != n
    }

    /// Drops a cancel that arrived after its request had already been answered.
    pub(crate) fn retire(&self, id: &Value) {
        self.lock().queued.retain(|x| x != id);
    }

    /// Marks `id` as the request being served until the guard drops.
    fn enter(self: &Arc<Self>, id: &Value) -> ActiveRequest {
        let mut inner = self.lock();
        let n = inner.queued.len();
        inner.queued.retain(|x| x != id);
        self.active_cancelled.store(inner.queued.len() != n, std::sync::atomic::Ordering::Release);
        inner.active = Some(id.clone());
        ActiveRequest(self.clone())
    }

    fn is_cancelled(&self) -> bool {
        self.active_cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct ActiveRequest(Arc<CancelState>);

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.active = None;
        self.0.active_cancelled.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Error text a handler returns when its request was cancelled; answered with `RequestCancelled`.
const CANCELLED: &str = "request cancelled";

pub struct Server {
    cdb_hint: Option<PathBuf>,
    cancel: Arc<CancelState>,
    /// Incremented by the stdin reader thread on every incoming RPC message so
    /// background semantic diagnostics can abort promptly when new input arrives.
    input_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Number of RPC messages popped and consumed by the main loop in [`Self::run`].
    consumed_seq: u64,
    /// A generated `.ninja` file used instead of a compile database; no workspace search.
    ninja: Option<PathBuf>,
    index: Option<Index>,
    /// True while `index` is a quick active-file partial index and the full build is still running.
    partial_index: bool,
    /// Minimum compile-database TU count before building a quick partial index.
    partial_min_tus: usize,
    /// Open document paths shared with the background startup indexer so it can build a partial index.
    startup_open: Arc<std::sync::Mutex<HashMap<u64, String>>>,
    /// Shared in-memory overlay of open buffers and virtual deletions for `OverlayFs`.
    overlay: Arc<crate::pp::vfs::OverlayStore>,
    /// Active virtual deletion tombstones (`path_key` -> normalized path) from `lightspeed/setOverlayDeletions`.
    tombstones: HashMap<u64, String>,
    docs: HashMap<u64, Doc>,
    fs_dirty: HashSet<String>,
    /// Disk changes observed while a background build is in flight, replayed when the full index lands.
    fs_dirty_during_build: HashSet<String>,
    /// Watcher overflow occurred while a background build was in flight.
    rescan_after_build: bool,
    /// Open document keys waiting for idle `Index::warm` (inactive regions + include links).
    warm_pending: HashSet<u64>,
    /// Open document paths waiting for a debounced or retried diagnostic publish.
    diag_pending: rustc_hash::FxHashSet<PathBuf>,
    /// Earliest instant at which debounced `didChange` diagnostics may publish.
    diag_due: Option<std::time::Instant>,
    /// Resolved compile database path currently loaded (watched for incremental reloads).
    cdb_path: Option<PathBuf>,
    /// Set when the compile database changes on disk while a full build is still running.
    cdb_reload_after_build: bool,
    events: Option<Sender<Msg>>,
    _watcher: Option<notify::RecommendedWatcher>,
    _cdb_watcher: Option<notify::RecommendedWatcher>,
    /// Workspace root (forward slashes); rename refuses to touch files outside it.
    root: Option<String>,
    /// Build the index on a background thread (set by [`Self::run`]); requests answer
    /// empty until it lands. Tests drive `handle` directly and index synchronously.
    background: bool,
    building: Option<Arc<Progress>>,
    progress_started: bool,
    last_progress: ((u32, u32), std::time::Instant),
    shutdown: bool,
    caps: ClientCaps,
    settings: Settings,
    /// Explicit CLI `--diagnostics` override (takes precedence over `initializationOptions`).
    diagnostics_cli: Option<DiagnosticsMode>,
    /// Last published `(version, digest)` per open document, to avoid duplicate notifications.
    diag_cache: HashMap<u64, (Option<i64>, u64)>,
    refresh_seq: u64,
    regions_dirty: bool,
    sem: SemanticCache,
    inc_cache: IncludeDirCache,
    pub exit_code: Option<i32>,
}

impl Server {
    pub fn new(cdb_hint: Option<PathBuf>) -> Self {
        Self {
            cdb_hint,
            cancel: Arc::default(),
            input_seq: Arc::default(),
            consumed_seq: 0,
            ninja: None,
            index: None,
            partial_index: false,
            partial_min_tus: PARTIAL_MIN_TUS,
            startup_open: Arc::default(),
            overlay: Arc::new(crate::pp::vfs::OverlayStore::new()),
            tombstones: HashMap::new(),
            docs: HashMap::new(),
            fs_dirty: HashSet::new(),
            fs_dirty_during_build: HashSet::new(),
            rescan_after_build: false,
            warm_pending: HashSet::new(),
            diag_pending: rustc_hash::FxHashSet::default(),
            diag_due: None,
            cdb_path: None,
            cdb_reload_after_build: false,
            events: None,
            _watcher: None,
            _cdb_watcher: None,
            root: None,
            background: false,
            building: None,
            progress_started: false,
            last_progress: ((0, 0), std::time::Instant::now()),
            shutdown: false,
            caps: ClientCaps::default(),
            settings: Settings {
                max_signatures: 3,
                certain_only: true,
                diagnostics: DiagnosticsMode::Off,
                auto_replace_auto: false,
            },
            diagnostics_cli: None,
            diag_cache: HashMap::new(),
            refresh_seq: 0,
            regions_dirty: false,
            sem: SemanticCache::default(),
            inc_cache: IncludeDirCache::default(),
            exit_code: None,
        }
    }

    /// Reads `{"signatureHelp": {"maxOverloads": n}, "references": {"certainOnly": bool}, "diagnostics": ...}` from `initializationOptions`
    /// or a `workspace/didChangeConfiguration` payload (optionally under `lightspeed`).
    /// Returns true if the effective diagnostics mode changed.
    pub(in crate::lsp) fn apply_settings(&mut self, v: &Value) -> bool {
        let prev_diag = self.diagnostics_mode();
        let v = v.get("lightspeed").unwrap_or(v);
        if let Some(n) = v.pointer("/signatureHelp/maxOverloads").and_then(Value::as_u64) {
            self.settings.max_signatures = (n as usize).clamp(1, 20);
        }
        if let Some(b) = v.pointer("/references/certainOnly").and_then(Value::as_bool) {
            self.settings.certain_only = b;
        }
        if let Some(m) = v.get("diagnostics").and_then(DiagnosticsMode::from_json) {
            self.settings.diagnostics = m;
        }
        if let Some(b) = v.get("autoReplaceAuto").and_then(Value::as_bool) {
            self.settings.auto_replace_auto = b;
        }
        self.diagnostics_mode() != prev_diag
    }

    /// Sets the CLI `--diagnostics` override (takes precedence over `initializationOptions`).
    pub fn set_diagnostics(&mut self, mode: Option<DiagnosticsMode>) {
        self.diagnostics_cli = mode;
    }

    /// Effective diagnostics mode (CLI flag overrides `initializationOptions`).
    pub fn diagnostics_mode(&self) -> DiagnosticsMode {
        self.diagnostics_cli.unwrap_or(self.settings.diagnostics)
    }

    /// Index from a generated `.ninja` file instead of a `compile_commands.json`.
    pub fn set_ninja(&mut self, path: Option<PathBuf>) {
        self.ninja = path;
    }

    pub fn index(&self) -> Option<&Index> {
        self.index.as_ref()
    }

    pub(in crate::lsp) fn text_of(&self, path: &str) -> Option<Text> {
        Overlay(&self.docs, self.index.as_ref()).text(path)
    }

    /// Whether the request being served has been cancelled.
    pub(in crate::lsp) fn cancel_check(&self) -> impl Fn() -> bool + Sync + use<> {
        let state = self.cancel.clone();
        move || state.is_cancelled()
    }

    /// `path` as the editor shows it now.
    pub(in crate::lsp) fn now(&self, path: &str) -> Option<Now> {
        let Some(d) = self.docs.get(&path_key(path)) else {
            let cur = self.text_of(path)?;
            return Some(Now { li: LineIndex::new(cur.as_str()), cur, from: None });
        };
        let cur = Text::Shared(d.text.clone());
        let from = d.ahead().then(|| {
            let old = Text::Shared(d.seen().clone());
            let em = stale::EditMap::between(old.as_str(), cur.as_str());
            (old, em)
        });
        Some(Now { li: LineIndex::new(cur.as_str()), cur, from })
    }

    /// Document path, the text the index has for it, and the byte offset of the request position
    /// in that text. When the buffer is ahead of the index the position is mapped back through the
    /// edit; `None` if the edit covers what the cursor is on.
    pub(in crate::lsp) fn cursor(&self, params: &Value) -> Option<(String, Text, u32)> {
        let path = uri_to_path(params["textDocument"]["uri"].as_str()?)?;
        let (line, col) = (params["position"]["line"].as_u64()? as u32, params["position"]["character"].as_u64()? as u32);
        let Some(d) = self.docs.get(&path_key(&path)).filter(|d| d.ahead()) else {
            let text = self.text_of(&path)?;
            let off = position_to_offset(text.as_str(), &LineIndex::new(text.as_str()), line, col);
            return Some((path, text, off));
        };
        let (cur, old) = (&*d.text, d.seen());
        let off = position_to_offset(cur, &LineIndex::new(cur), line, col);
        let (a, b) = identifier_at(cur, off).unwrap_or((off, off));
        let (span_a, span_b) = (off.min(a), off.max(b));
        let (old_a, _) = stale::EditMap::between(old, cur).new_to_old(old, cur, span_a, span_b)?;
        Some((path, Text::Shared(old.clone()), old_a.saturating_add(off - span_a)))
    }

    /// Whether `method` can be answered without first indexing the buffer's pending edit.
    pub(in crate::lsp) fn can_defer(&self, method: &str, params: &Value) -> bool {
        const DEFERRABLE: &[&str] = &[
            "textDocument/definition",
            "textDocument/declaration",
            "textDocument/implementation",
            "textDocument/typeDefinition",
            "textDocument/references",
            "textDocument/hover",
        ];
        if !DEFERRABLE.contains(&method) {
            return false;
        }
        let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return false };
        let req_key = path_key(&path);
        // Another open buffer's pending edit must be indexed first, unless it only touches comments
        // (the answer is then mapped through it, see `now`); hover shows doc comments, so it never waits.
        let hover = method == "textDocument/hover";
        if !self.fs_dirty.is_empty()
            || self.docs.iter().any(|(&k, d)| {
                d.dirty && k != req_key && (hover || !(d.ahead() && stale::EditMap::between(d.seen(), &d.text).comment_only(d.seen(), &d.text)))
            })
        {
            return false;
        }
        if let Some(idx) = self.index.as_ref()
            && (idx.has_queued_stale() || idx.file_index(&path).is_some_and(|i| idx.files[i].stale))
        {
            return false;
        }
        let Some(d) = self.docs.get(&req_key).filter(|d| d.dirty) else { return true };
        let (Some(line), Some(col)) = (params["position"]["line"].as_u64(), params["position"]["character"].as_u64()) else { return false };
        if !d.ahead() {
            return false;
        }
        let (cur, old) = (&*d.text, d.seen());
        let off = position_to_offset(cur, &LineIndex::new(cur), line as u32, col as u32);
        let em = stale::EditMap::between(old, cur);
        let (a, b) = identifier_at(cur, off).unwrap_or((off, off));
        let (span_a, span_b) = (off.min(a), off.max(b));
        em.new_to_old(old, cur, span_a, span_b).is_some() && !em.touches_line(cur, off)
    }
}
