//! The running server: the message loop, background indexing, the file watcher and applying edits to the index.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use serde_json::{Value, json};

use super::transport::{read_frame, write_frame, error};
use super::{Msg, PROGRESS_TOKEN, Server, uri_to_path};
use crate::workspace::compile_commands::CompileDb;
use crate::base::hash::hash_bytes;
use crate::workspace::index::{Index, IndexConfig, Progress};
use crate::pp::vfs::{normalize_path, path_key};

const IDLE_FLUSH: Duration = Duration::from_millis(150);
pub(in crate::lsp) const DIAG_DEBOUNCE: Duration = Duration::from_millis(500);
/// How long one `apply` spends re-indexing files changed on disk before serving the next message.
const FS_SLICE: Duration = Duration::from_millis(50);
/// How often an idle server compares every stored file with the disk, to catch changes the watcher missed.
const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// How many answered request ids are remembered to tell a late `$/cancelRequest` from an early one.
const ANSWERED_MEMORY: usize = 1024;

pub(super) fn is_source_ext(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(e.to_ascii_lowercase().as_str(), "c" | "cc" | "cpp" | "cxx" | "c++" | "h" | "hh" | "hpp" | "hxx" | "inl" | "ipp" | "tpp")
    })
}

/// Result of applying pending edits and disk changes to the index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::lsp) struct Applied {
    /// Whether the index was updated.
    pub changed: bool,
    /// Whether the applied changes can affect semantic tokens of documents other than
    /// a plainly edited open buffer (e.g., disk changes, stale queue, or an edited file
    /// included by another open document).
    pub refresh_tokens: bool,
}

impl Server {
    /// Serves until the client exits or closes stdin. Returns the exit code.
    pub fn run(mut self, input: impl BufRead + Send + 'static, mut output: impl Write + Send + 'static) -> i32 {
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = channel();
        self.events = Some(tx.clone());
        self.background = true;
        let reader_tx = tx;
        let cancel = self.cancel.clone();
        let input_seq = self.input_seq.clone();
        std::thread::spawn(move || {
            let mut input = input;
            loop {
                match read_frame(&mut input) {
                    Ok(Some(buf)) => match serde_json::from_slice::<Value>(&buf) {
                        Ok(v) => {
                            input_seq.fetch_add(1, std::sync::atomic::Ordering::Release);
                            if v["method"] == "$/cancelRequest" {
                                cancel.cancel(v["params"]["id"].clone());
                            }
                            if reader_tx.send(Msg::Rpc(v)).is_err() {
                                return;
                            }
                        }
                        Err(e) => eprintln!("lightspeed: bad JSON: {e}"),
                    },
                    _ => {
                        let _ = reader_tx.send(Msg::Eof);
                        return;
                    }
                }
            }
        });

        let mut out = Vec::new();
        let sweeping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut last_sweep = std::time::Instant::now();
        // Messages already read from the client, so stale requests can be cancelled before they run.
        let mut queue: std::collections::VecDeque<Msg> = std::collections::VecDeque::new();
        // Ids of the most recently answered requests, oldest first.
        let mut answered: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
        loop {
            self.tick_progress(&mut out);
            // Leftover file changes (a branch switch) are worked off in slices between requests.
            let now = std::time::Instant::now();
            let diag_held = self.diag_due.is_some_and(|due| due > now);
            let mut wait = if (!self.fs_dirty.is_empty() || self.index.as_ref().is_some_and(|i| i.has_queued_stale())) && self.index.is_some() {
                Duration::from_millis(1)
            } else if (!self.warm_pending.is_empty() || (!self.diag_pending.is_empty() && !diag_held)) && self.index.is_some() {
                Duration::from_millis(25)
            } else if self.building.is_some() {
                Duration::from_millis(100)
            } else {
                IDLE_FLUSH
            };
            if let Some(due) = self.diag_due
                && !self.diag_pending.is_empty()
                && self.index.is_some()
            {
                wait = wait.min(due.saturating_duration_since(now));
            }
            let next = match queue.pop_front() {
                Some(m) => Ok(m),
                None => rx.recv_timeout(wait),
            };
            if next.is_ok() {
                queue.extend(rx.try_iter());
            }
            match next {
                Ok(Msg::Rpc(v)) => {
                    self.consumed_seq += 1;
                    if v["method"] == "$/cancelRequest" {
                        // Requests are answered in arrival order, so a cancel for an id answered
                        // before this point is late; one for an unseen id precedes its request.
                        let id = &v["params"]["id"];
                        if answered.contains(id) {
                            self.cancel.retire(id);
                        }
                    } else if let Some(id) = v.get("id").filter(|_| v.get("method").is_some()).cloned() {
                        if self.cancel.take_queued(&id) {
                            out.push(error(&id, -32800, "request cancelled"));
                        } else {
                            self.handle(v, &mut out);
                        }
                        if let Some(pos) = answered.iter().position(|a| *a == id) {
                            answered.remove(pos);
                        } else if answered.len() >= ANSWERED_MEMORY {
                            answered.pop_front();
                        }
                        answered.push_back(id);
                    } else {
                        self.handle(v, &mut out);
                    }
                }
                Ok(Msg::Fs(p)) => {
                    if let Some(p) = p.to_str() {
                        let mut p = p.to_owned();
                        normalize_path(&mut p);
                        self.inc_cache.invalidate_dir_of(&p);
                        if self.building.is_some() {
                            self.fs_dirty_during_build.insert(p.clone());
                        }
                        self.fs_dirty.insert(p);
                    }
                }
                Ok(Msg::Rescan) => {
                    self.inc_cache.clear();
                    if self.building.is_some() {
                        self.rescan_after_build = true;
                    }
                    // The watcher lost events: compare every stored file with the disk.
                    if let Some(idx) = self.index.as_ref() {
                        let stale = idx.texts.stale_paths();
                        crate::log!("lightspeed: file watcher lost events; {} changed files found", stale.len());
                        for mut p in stale {
                            normalize_path(&mut p);
                            if self.building.is_some() {
                                self.fs_dirty_during_build.insert(p.clone());
                            }
                            self.fs_dirty.insert(p);
                        }
                    }
                }
                Ok(Msg::CdbChanged) => {
                    // Coalesce bursty filesystem events from an atomic rename.
                    queue.retain(|m| !matches!(m, Msg::CdbChanged));
                    if self.building.is_some() {
                        self.cdb_reload_after_build = true;
                    } else {
                        self.reload_cdb(&mut out);
                    }
                }
                Ok(Msg::PartialIndex(idx, ms)) => {
                    self.install_partial_index(*idx, ms, &mut out);
                }
                Ok(Msg::Indexed(idx, ms)) => {
                    self.finish_full_index(*idx, ms, &mut out);
                }
                Ok(Msg::Eof) | Err(RecvTimeoutError::Disconnected) => return i32::from(!self.shutdown),
                Err(RecvTimeoutError::Timeout) => {
                    let applied = self.apply_detailed(false);
                    if applied.changed || self.regions_dirty {
                        self.regions_dirty = false;
                        if applied.refresh_tokens {
                            self.refresh_tokens(&mut out);
                            self.refresh_open_diagnostics();
                        }
                        self.publish_all_inactive_regions(&mut out);
                        self.publish_all_diagnostics(&mut out);
                    } else if self.warm_one_pending(&mut out) {
                        // Warmed one open document while idle; return to the loop so client requests aren't delayed.
                    } else if self.flush_pending_diagnostics(&mut out) {
                        // Retried cancelled semantic diagnostics while idle.
                    } else if !self.partial_index
                        && let Some(idx) = self.index.as_mut()
                        && idx.maintain()
                    {
                        crate::log!("lightspeed: compacted the index while idle");
                    } else if self.building.is_none() && last_sweep.elapsed() >= SWEEP_EVERY && !sweeping.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        last_sweep = std::time::Instant::now();
                        self.sweep(sweeping.clone());
                    }
                }
            }
            for m in out.drain(..) {
                if write_frame(&mut output, &m).is_err() {
                    return 1;
                }
            }
            if let Some(code) = self.exit_code {
                return code;
            }
        }
    }

    /// Checks every stored file against the disk on a background thread (a stat each, serialized
    /// by the OS, so deliberately not in parallel) and reports the changed ones like watcher events.
    fn sweep(&self, running: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let (Some(idx), Some(tx)) = (self.index.as_ref(), self.events.clone()) else {
            running.store(false, std::sync::atomic::Ordering::Release);
            return;
        };
        let store = idx.texts.clone();
        let _ = std::thread::Builder::new().name("lightspeed-sweep".into()).spawn(move || {
            for p in store.stale_paths_serial() {
                let _ = tx.send(Msg::Fs(p.into()));
            }
            running.store(false, std::sync::atomic::Ordering::Release);
        });
    }

    /// Publishes build progress (`x/y` in the status bar) at most every 100 ms.
    pub(in crate::lsp) fn tick_progress(&mut self, out: &mut Vec<Value>) {
        let Some(p) = self.building.as_ref().filter(|_| self.progress_started) else { return };
        let snap = p.snapshot();
        if snap == self.last_progress.0 || self.last_progress.1.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last_progress = (snap, std::time::Instant::now());
        out.push(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": PROGRESS_TOKEN, "value": {
            "kind": "report",
            "message": format!("{}/{}", snap.0, snap.1),
            "percentage": if snap.1 > 0 { u64::from(snap.0) * 100 / u64::from(snap.1) } else { 0 },
        }}}));
    }

    pub(in crate::lsp) fn install_partial_index(&mut self, idx: Index, ms: f64, out: &mut Vec<Value>) {
        // Never overwrite an already-installed full index with a late partial build.
        if self.building.is_none() {
            return;
        }
        crate::log!("lightspeed: partial index ready ({} files, {} symbols) in {:.0} ms", idx.live_files().count(), idx.db.len(), ms);
        self.index = Some(idx);
        self.partial_index = true;
        for d in self.docs.values_mut() {
            d.dirty = true;
            d.indexed = None;
        }
        self.apply_pending();
        self.refresh_tokens(out);
        self.warm_pending.clear();
        for &k in self.docs.keys() {
            self.warm_pending.insert(k);
        }
    }

    pub(in crate::lsp) fn finish_full_index(&mut self, idx: Index, ms: f64, out: &mut Vec<Value>) {
        self.install_index(idx, ms);
        self.partial_index = false;
        self.building = None;
        self.diag_due = None;
        if let Ok(mut open) = self.startup_open.lock() {
            open.clear();
        }
        if std::mem::take(&mut self.progress_started) {
            out.push(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": PROGRESS_TOKEN, "value": {"kind": "end", "message": "done"}}}));
        }
        // Replay disk changes and watcher overflows observed while the full build ran.
        self.fs_dirty.extend(self.fs_dirty_during_build.drain());
        if std::mem::take(&mut self.rescan_after_build)
            && let Some(idx) = self.index.as_ref()
        {
            for mut p in idx.texts.stale_paths() {
                normalize_path(&mut p);
                self.fs_dirty.insert(p);
            }
        }
        // Force every open buffer to be reconciled against the newly installed full index,
        // even if an earlier edit was already applied to the throwaway partial index.
        for d in self.docs.values_mut() {
            d.dirty = true;
            d.indexed = None;
        }
        self.apply_pending();
        self.refresh_tokens(out);
        self.warm_pending.clear();
        if self.background {
            for &k in self.docs.keys() {
                self.warm_pending.insert(k);
            }
        } else {
            if let Some(idx) = self.index.as_mut() {
                for d in self.docs.values() {
                    idx.warm(&d.path, &d.text);
                }
            }
            self.publish_all_inactive_regions(out);
            self.publish_all_diagnostics(out);
        }
        if std::mem::take(&mut self.cdb_reload_after_build) {
            self.reload_cdb(out);
        }
    }

    /// Incrementally applies changes from the active compile database on disk.
    /// Small diffs (<= 256 TUs) patch the live index in place without restarting or
    /// re-indexing unchanged TUs; large diffs trigger a clean two-stage rebuild.
    pub(in crate::lsp) fn reload_cdb(&mut self, out: &mut Vec<Value>) {
        const INCREMENTAL_MAX_TUS: usize = 256;
        let Some(cdb_path) = self.cdb_path.clone() else { return };
        if !cdb_path.is_file() {
            return;
        }
        let use_ninja = self.ninja.is_some();
        let loaded = if use_ninja { CompileDb::load_ninja(&cdb_path) } else { CompileDb::load(&cdb_path) };
        let mut new_cdb = match loaded {
            Ok(db) => db,
            Err(e) => {
                crate::log!("lightspeed: CDB reload skipped ({}): {e}", cdb_path.display());
                return;
            }
        };
        new_cdb.add_system_includes();

        let Some(idx) = self.index.as_mut() else {
            let root = self.root.clone();
            self.start_index(root.as_deref());
            return;
        };

        let preview = idx.diff_cdb(&new_cdb);
        if preview.is_empty() {
            crate::log!("lightspeed: CDB reloaded with 0 TU changes");
            return;
        }
        if preview.dirty_tus.len() + preview.removed_tus.len() > INCREMENTAL_MAX_TUS {
            crate::log!(
                "lightspeed: CDB changed {} TUs (> {}); rebuilding index",
                preview.dirty_tus.len() + preview.removed_tus.len(),
                INCREMENTAL_MAX_TUS
            );
            let root = self.root.clone();
            self.start_index(root.as_deref());
            return;
        }

        let t0 = std::time::Instant::now();
        let diff = idx.apply_cdb(new_cdb);
        let mut touched = hashbrown::HashSet::new();
        for p in diff.dirty_tus.iter().chain(diff.dirty_headers.iter()) {
            if !touched.insert(path_key(p)) {
                continue;
            }
            let open = self.docs.get(&path_key(p)).map(|d| d.text.clone());
            idx.update(p, open.as_deref());
        }
        idx.flush();
        crate::log!(
            "lightspeed: incremental CDB reload ({} dirty TUs, {} dirty headers, {} removed) in {:.1} ms",
            diff.dirty_tus.len(),
            diff.dirty_headers.len(),
            diff.removed_tus.len(),
            t0.elapsed().as_secs_f64() * 1e3
        );
        self.refresh_tokens(out);
        for &k in self.docs.keys() {
            self.warm_pending.insert(k);
        }
        if !self.background {
            if let Some(idx) = self.index.as_mut() {
                for d in self.docs.values() {
                    idx.warm(&d.path, &d.text);
                }
            }
            self.publish_all_inactive_regions(out);
            self.publish_all_diagnostics(out);
        }
    }

    /// Warms one pending open document while idle, returning true if work was done.
    pub(in crate::lsp) fn warm_one_pending(&mut self, out: &mut Vec<Value>) -> bool {
        while let Some(&key) = self.warm_pending.iter().next() {
            self.warm_pending.remove(&key);
            let Some((path, text)) = self.docs.get(&key).map(|d| (d.path.clone(), d.text.clone())) else {
                continue;
            };
            let Some(idx) = self.index.as_mut() else {
                self.warm_pending.clear();
                return false;
            };
            if !idx.has_inactive_regions(&path) {
                idx.warm(&path, &text);
            }
            self.publish_inactive_regions(&path, out);
            self.publish_diagnostics(&path, out);
            return true;
        }
        false
    }

    /// Ensures `path` has its include links and inactive regions populated before a request
    /// that relies on them (e.g. `textDocument/documentLink`).
    pub(in crate::lsp) fn warm_doc_if_needed(&mut self, path: &str) {
        let key = path_key(path);
        self.warm_pending.remove(&key);
        let Some(d) = self.docs.get(&key) else { return };
        let Some(idx) = self.index.as_mut() else { return };
        if !idx.has_inactive_regions(&d.path) {
            idx.warm(&d.path, &d.text);
            if self.caps.inactive_regions {
                self.regions_dirty = true;
            }
        }
    }

    pub(in crate::lsp) fn install_index(&mut self, idx: Index, ms: f64) {
        crate::log!("lightspeed: indexed {} files, {} symbols in {:.0} ms", idx.live_files().count(), idx.db.len(), ms);
        crate::log!("{}", idx.stats.report(rayon::current_num_threads()));
        crate::log!("{}", idx.memory_report());
        let (store, shared, overlay) = (idx.texts.clone(), idx.shared.clone(), idx.overlay.clone());
        let open_flag_sets = idx.open_doc_base_flag_sets(self.docs.values().map(|d| d.path.as_str()));
        let files: Vec<(String, bool)> = idx.live_files().map(|(_, f)| (f.path.clone(), f.is_tu)).collect();
        self.index = Some(idx);
        // Prebuild open documents' shared base prologues first, then compress all files and warm header directives in the background.
        let _ = std::thread::Builder::new().name("lightspeed-texts".into()).spawn(move || {
            use rayon::prelude::*;
            let t = std::time::Instant::now();
            store.reserve(files.len());
            let warm = || {
                if !open_flag_sets.is_empty() {
                    open_flag_sets.par_iter().for_each(|fs| {
                        let mut pp = crate::pp::Preprocessor::new(
                            crate::pp::vfs::OverlayFs::new(overlay.clone()),
                            crate::pp::PpConfig::default(),
                        );
                        pp.set_shared(shared.clone());
                        pp.prebuild_base_prologue(fs);
                    });
                }
                files.par_iter().for_each(|(p, is_tu)| {
                    if overlay.get(p).is_some() {
                        return;
                    }
                    if let Some(text) = store.get(p)
                        && !*is_tu
                    {
                        shared.warm_header(p, &text, &overlay);
                    }
                });
            };
            let threads = (rayon::current_num_threads() / 4).clamp(2, 8);
            match rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("lightspeed-warm-{i}"))
                .build()
            {
                Ok(pool) => pool.install(warm),
                Err(_) => warm(),
            }
            let (n, raw, packed) = store.stats();
            crate::log!("lightspeed: cached {n} files, {} MB as {} MB in {:.1} s", raw >> 20, packed >> 20, t.elapsed().as_secs_f64());
        });
    }

    /// Returns a user-facing warning when no usable compile database was found.
    pub(in crate::lsp) fn start_index(&mut self, root: Option<&str>) -> Option<String> {
        let mut warning = None;
        self.root = root.map(|r| r.replace('\\', "/").trim_end_matches('/').to_owned());
        let found = |root: Option<&str>| {
            let root = Path::new(root?);
            [
                "compile_commands.bin",
                "build/compile_commands.bin",
                "out/compile_commands.bin",
                "compile_commands.json",
                "build/compile_commands.json",
                "out/compile_commands.json",
            ]
            .iter()
            .map(|r| root.join(r))
            .find(|p| p.is_file())
        };
        let use_ninja = self.ninja.is_some();
        let cdb_path = match (self.ninja.clone(), self.cdb_hint.clone()) {
            (Some(n), _) if n.is_file() => Some(n),
            (Some(n), _) => {
                warning = Some(format!("lightspeed: ninja file {} not found; nothing indexed", n.display()));
                None
            }
            (None, Some(h)) if h.is_file() => Some(h),
            (None, Some(h)) => {
                warning = Some(format!("lightspeed: compile database {} not found; searching the workspace", h.display()));
                found(root)
            }
            (None, None) => found(root),
        };
        self.cdb_path = cdb_path.clone();
        if cdb_path.is_none() && !use_ninja {
            warning = Some("lightspeed: no compile_commands.bin or compile_commands.json found (workspace root, build/, out/); nothing indexed".into());
        }
        if let Some(w) = &warning {
            eprintln!("{w}");
        }
        let load = move |p: Option<PathBuf>| match p.as_ref().map(|p| if use_ninja { CompileDb::load_ninja(p) } else { CompileDb::load(p) }) {
            Some(Ok(mut db)) => {
                let n = db.add_system_includes();
                crate::log!("lightspeed: {n} built-in include dirs discovered");
                db
            }
            Some(Err(e)) => {
                eprintln!("lightspeed: {e}");
                CompileDb::default()
            }
            None => CompileDb::default(),
        };
        let t0 = std::time::Instant::now();
        let cfg = IndexConfig { cache: cdb_path.as_deref().and_then(crate::store::CacheConfig::for_project), ..IndexConfig::default() };
        let cdb_watch_path = cdb_path.clone();
        let overlay = self.overlay.clone();
        match self.events.clone().filter(|_| self.background) {
            Some(tx) => {
                let progress = Arc::new(Progress::default());
                self.building = Some(progress.clone());
                let startup_open = self.startup_open.clone();
                let partial_min_tus = self.partial_min_tus;
                // Parsing a huge compile database must not delay the `initialize` reply.
                let spawned = std::thread::Builder::new().name("lightspeed-index".into()).stack_size(16 << 20).spawn(move || {
                    let cdb = load(cdb_path);
                    if cdb.entries.len() >= partial_min_tus {
                        let open_paths: Vec<String> = startup_open.lock().map(|g| g.values().cloned().collect()).unwrap_or_default();
                        if !open_paths.is_empty() {
                            let sub = cdb.subset_for(&open_paths);
                            if !sub.entries.is_empty() {
                                let tp = std::time::Instant::now();
                                let partial = Index::build_with_overlay(
                                    sub,
                                    IndexConfig { cache: None, ..IndexConfig::default() },
                                    None,
                                    overlay.clone(),
                                );
                                let _ = tx.send(Msg::PartialIndex(Box::new(partial), tp.elapsed().as_secs_f64() * 1e3));
                            }
                        }
                    }
                    let idx = Index::build_with_overlay(cdb, cfg, Some(&progress), overlay);
                    let _ = tx.send(Msg::Indexed(Box::new(idx), t0.elapsed().as_secs_f64() * 1e3));
                });
                if let Err(e) = spawned {
                    eprintln!("lightspeed: cannot start indexing thread: {e}");
                    self.building = None;
                }
            }
            None => {
                let idx = Index::build_with_overlay(load(cdb_path), cfg, None, overlay);
                self.install_index(idx, t0.elapsed().as_secs_f64() * 1e3);
            }
        }
        let cdb_key = cdb_watch_path.as_ref().and_then(|p| p.to_str()).map(|s| {
            let mut norm = s.to_owned();
            normalize_path(&mut norm);
            path_key(&norm)
        });
        if self._watcher.is_none()
            && let (Some(root), Some(tx)) = (root, self.events.clone())
        {
            use notify::{EventKind, RecursiveMode, Watcher};
            let w = notify::recommended_watcher(move |ev: notify::Result<notify::Event>| {
                let Ok(ev) = ev else {
                    let _ = tx.send(Msg::Rescan);
                    return;
                };
                if ev.need_rescan() {
                    let _ = tx.send(Msg::Rescan);
                }
                if matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    // A removed or renamed directory takes its files with it, and has no extension to filter on.
                    let moved = matches!(ev.kind, EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_)));
                    for p in ev.paths {
                        if let Some(ck) = cdb_key
                            && let Some(s) = p.to_str()
                        {
                            let mut norm = s.to_owned();
                            normalize_path(&mut norm);
                            if path_key(&norm) == ck {
                                let _ = tx.send(Msg::CdbChanged);
                                continue;
                            }
                        }
                        if is_source_ext(&p) || (moved && p.extension().is_none()) {
                            let _ = tx.send(Msg::Fs(p));
                        }
                    }
                }
            });
            if let Ok(mut w) = w
                && w.watch(Path::new(root), RecursiveMode::Recursive).is_ok()
            {
                self._watcher = Some(w);
            }
        }
        // Watch the CDB parent directory separately if it lives outside the workspace root (or if no root watcher exists).
        if self._cdb_watcher.is_none()
            && let (Some(cdb_p), Some(ck), Some(tx)) = (cdb_watch_path.as_ref(), cdb_key, self.events.clone())
            && let Some(parent) = cdb_p.parent()
        {
            let under_root = self._watcher.is_some()
                && root.is_some_and(|r| {
                    let mut nr = r.to_owned();
                    normalize_path(&mut nr);
                    let mut np = parent.to_string_lossy().into_owned();
                    normalize_path(&mut np);
                    if cfg!(windows) {
                        np.to_ascii_lowercase().starts_with(&nr.to_ascii_lowercase())
                    } else {
                        np.starts_with(&nr)
                    }
                });
            if !under_root {
                use notify::{EventKind, RecursiveMode, Watcher};
                let w = notify::recommended_watcher(move |ev: notify::Result<notify::Event>| {
                    let Ok(ev) = ev else { return };
                    if matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                        for p in ev.paths {
                            if let Some(s) = p.to_str() {
                                let mut norm = s.to_owned();
                                normalize_path(&mut norm);
                                if path_key(&norm) == ck {
                                    let _ = tx.send(Msg::CdbChanged);
                                    break;
                                }
                            }
                        }
                    }
                });
                if let Ok(mut w) = w
                    && w.watch(parent, RecursiveMode::NonRecursive).is_ok()
                {
                    self._cdb_watcher = Some(w);
                }
            }
        }
        warning
    }

    /// Applies buffered edits and disk changes to the index; true if anything changed.
    pub fn apply_pending(&mut self) -> bool {
        self.apply_detailed(false).changed
    }

    /// A closed file the request is about may be stale beyond the eager limit, which nothing else refreshes.
    pub(in crate::lsp) fn refresh_stale_target(&mut self, params: &Value) {
        let Some(path) = params["textDocument"]["uri"].as_str().or_else(|| params["data"]["uri"].as_str()).and_then(uri_to_path) else { return };
        let Some(idx) = self.index.as_mut() else { return };
        if idx.take_stale(&path) {
            let open = self.docs.get(&path_key(&path)).map(|d| d.text.clone());
            idx.update(&path, open.as_deref());
            idx.flush();
            if open.is_some() {
                self.regions_dirty = true;
            }
        }
    }

    /// With `defer`, edits to buffers the index already knows are left pending: the caller answers
    /// from the index as it is and maps positions through the edit (see `stale`).
    pub(in crate::lsp) fn apply(&mut self, defer: bool) -> bool {
        self.apply_detailed(defer).changed
    }

    pub(in crate::lsp) fn apply_detailed(&mut self, defer: bool) -> Applied {
        let Some(idx) = self.index.as_mut() else { return Applied::default() };
        let mut changed = false;
        let mut refresh_tokens = false;
        let mut edited_docs: Vec<u64> = Vec::new();
        let mut doc_batch: Vec<(String, Option<std::sync::Arc<str>>)> = Vec::new();
        for (&key, d) in self.docs.iter_mut() {
            if self.tombstones.contains_key(&key) {
                d.dirty = false;
                d.indexed = Some(d.text.clone());
                continue;
            }
            if !d.dirty {
                // Beyond the eager limit nothing else refreshes a stale open file.
                if !defer && idx.take_stale(&d.path) {
                    doc_batch.push((d.path.clone(), Some(d.text.clone())));
                    changed = true;
                    refresh_tokens = true;
                }
                continue;
            }
            if defer && d.indexed.is_some() {
                continue;
            }
            d.dirty = false;
            let stale = idx.take_stale(&d.path);
            let unchanged = idx.file_index(&d.path).is_some_and(|i| idx.files[i].content_hash == hash_bytes(d.text.as_bytes()));
            if stale || !unchanged {
                doc_batch.push((d.path.clone(), Some(d.text.clone())));
                changed = true;
                if stale {
                    refresh_tokens = true;
                } else {
                    edited_docs.push(key);
                }
            }
            d.indexed = Some(d.text.clone());
        }
        if !doc_batch.is_empty() {
            idx.update_batch(&doc_batch);
        }
        // Without a budget a checkout touching thousands of files would block requests until it is indexed.
        const BG_BATCH_CAP: usize = 64;
        let deadline = self.background.then(|| std::time::Instant::now() + FS_SLICE);
        let mut gone_dirs = Vec::new();
        let mut known_dirs: Option<hashbrown::HashSet<u64>> = None;
        let mut fs_batch: Vec<(String, Option<std::sync::Arc<str>>)> = Vec::new();
        while let Some(p) = self.fs_dirty.iter().next().cloned() {
            self.fs_dirty.remove(&p);
            // The editor's buffer is the truth for open files — except tombstoned ones,
            // which must still be removed (and their dependents invalidated) on replay.
            let key = path_key(&p);
            if self.docs.contains_key(&key) && !self.tombstones.contains_key(&key) {
                continue;
            }
            if !is_source_ext(Path::new(&p)) {
                if !Path::new(&p).exists() {
                    gone_dirs.push(format!("{p}/"));
                }
                continue;
            }
            let wanted = idx.file_index(&p).is_some()
                || idx.cdb.get(&p).is_some()
                || {
                    // A new file next to indexed ones; build output and vendored trees are not worth indexing unasked.
                    let dirs = known_dirs.get_or_insert_with(|| idx.live_files().filter_map(|(_, f)| f.path.rsplit_once('/').map(|d| path_key(d.0))).collect());
                    p.rsplit_once('/').is_some_and(|d| dirs.contains(&path_key(d.0)))
                };
            if wanted {
                fs_batch.push((p, None));
                changed = true;
                refresh_tokens = true;
            }
            if self.background && fs_batch.len() >= BG_BATCH_CAP {
                break;
            }
        }
        if !fs_batch.is_empty() {
            idx.update_batch(&fs_batch);
        }
        // Files whose headers changed their macros are re-analysed in parallel, within the same time budget.
        let mut stale_batch: Vec<(String, Option<std::sync::Arc<str>>)> = Vec::new();
        while !defer && idx.has_queued_stale() && !deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            let Some(p) = idx.next_stale() else { break };
            let key = path_key(&p);
            let open = (!self.tombstones.contains_key(&key))
                .then(|| self.docs.get(&key).map(|d| d.text.clone()))
                .flatten();
            stale_batch.push((p, open));
            changed = true;
            refresh_tokens = true;
            if self.background && stale_batch.len() >= BG_BATCH_CAP {
                break;
            }
        }
        if !stale_batch.is_empty() {
            idx.update_batch(&stale_batch);
        }
        if !gone_dirs.is_empty() {
            let doomed: Vec<String> = idx
                .live_files()
                .filter(|(_, f)| gone_dirs.iter().any(|d| f.path.len() > d.len() && f.path.as_bytes()[..d.len()].eq_ignore_ascii_case(d.as_bytes())))
                .map(|(_, f)| f.path.clone())
                .filter(|p| !self.docs.contains_key(&path_key(p)))
                .collect();
            for p in doomed {
                idx.remove(&p);
                changed = true;
                refresh_tokens = true;
            }
        }
        idx.flush();
        if !refresh_tokens && !edited_docs.is_empty() && self.docs.len() > 1 {
            let edited_fis: Vec<(u64, u32)> = edited_docs
                .iter()
                .filter_map(|&k| self.docs.get(&k).and_then(|d| idx.file_index(&d.path)).map(|fi| (k, fi as u32)))
                .collect();
            if !edited_fis.is_empty() {
                refresh_tokens = self.docs.iter().any(|(&k, d)| {
                    let Some(other_fi) = idx.file_index(&d.path) else { return false };
                    let reach = idx.reachable_files(other_fi);
                    edited_fis.iter().any(|&(ek, efi)| ek != k && reach.contains(&efi))
                });
            }
        }
        if changed {
            self.regions_dirty = true;
        }
        Applied { changed, refresh_tokens }
    }

    /// Asks the client to re-request semantic tokens: classifications depend on the whole index.
    pub(in crate::lsp) fn refresh_tokens(&mut self, out: &mut Vec<Value>) {
        if self.caps.token_refresh {
            self.refresh_seq += 1;
            out.push(json!({"jsonrpc": "2.0", "id": format!("lightspeed-refresh-{}", self.refresh_seq), "method": "workspace/semanticTokens/refresh"}));
        }
    }

    /// Publishes inactive `#if`/`#ifdef` regions for one open document.
    pub(in crate::lsp) fn publish_inactive_regions(&self, path: &str, out: &mut Vec<Value>) {
        if !self.caps.inactive_regions {
            return;
        }
        let (Some(idx), Some(doc)) = (self.index.as_ref(), self.docs.get(&path_key(path))) else { return };
        let skipped = idx.inactive_regions(&doc.path);
        let text = doc.text.as_ref();
        let bytes = text.as_bytes();
        let li = crate::LineIndex::new(text);
        let mut regions = Vec::with_capacity(skipped.len());
        for &(mut a, b) in skipped {
            let b = (b as usize).min(bytes.len());
            let mut s = (a as usize).min(b);
            // Advance past the remainder of the `#if`/`#else` directive line so only body lines dim.
            if let Some(nl) = bytes[s..b].iter().position(|&ch| ch == b'\n') {
                s += nl + 1;
            }
            a = s as u32;
            if s >= b {
                continue;
            }
            let (sl, sc) = super::position::offset_to_position(text, &li, a);
            let (el, ec) = super::position::offset_to_position(text, &li, b as u32);
            regions.push(json!({"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}}));
        }
        out.push(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/inactiveRegions",
            "params": {
                "textDocument": {"uri": super::position::path_to_uri(&doc.path)},
                "regions": regions,
            }
        }));
    }

    /// Publishes inactive `#if`/`#ifdef` regions for all currently open documents.
    pub(in crate::lsp) fn publish_all_inactive_regions(&self, out: &mut Vec<Value>) {
        if !self.caps.inactive_regions || self.index.is_none() {
            return;
        }
        let paths: Vec<String> = self.docs.values().map(|d| d.path.clone()).collect();
        for p in paths {
            self.publish_inactive_regions(&p, out);
        }
    }

    /// Re-warms open documents whose reachable headers changed so their diagnostics stay current.
    pub(in crate::lsp) fn refresh_open_diagnostics(&mut self) {
        if !self.diagnostics_mode().is_enabled() || self.partial_index || self.building.is_some() {
            return;
        }
        let Some(idx) = self.index.as_mut() else { return };
        let open: Vec<(String, Arc<str>)> = self.docs.values().map(|d| (d.path.clone(), d.text.clone())).collect();
        for (p, text) in open {
            idx.warm(&p, &text);
        }
    }

    /// Returns true when the reader thread has received RPC input that the main loop has not yet consumed.
    pub(in crate::lsp) fn has_pending_input(&self) -> bool {
        self.input_seq.load(std::sync::atomic::Ordering::Acquire) != self.consumed_seq
    }

    /// Publishes Phase 1 + Phase 2 diagnostics for one open document (when diagnostics are enabled).
    /// Returns `true` if completed or skipped normally, or `false` if cancelled due to pending input.
    pub(in crate::lsp) fn publish_diagnostics(&mut self, path: &str, out: &mut Vec<Value>) -> bool {
        let mode = self.diagnostics_mode();
        if !mode.is_enabled()
            || self.partial_index
            || self.building.is_some()
            || self.cdb_reload_after_build
        {
            return true;
        }
        let Some(idx) = self.index.as_ref() else { return true };
        if idx.is_dirty() {
            return true;
        }
        let key = path_key(path);
        let Some(doc) = self.docs.get(&key) else { return true };
        if doc.dirty || doc.ahead() {
            return true;
        }
        if self.diag_due.is_some_and(|due| std::time::Instant::now() < due)
            && self.diag_pending.contains(Path::new(&doc.path))
        {
            return true;
        }
        let Some(data) = idx.diagnostics(&doc.path) else { return true };

        let mut combined: Vec<crate::diagnostics::Diagnostic> = if mode.includes_syntax() {
            data.diagnostics.clone()
        } else {
            Vec::new()
        };

        if mode.includes_semantic() && data.is_exact_tu && !data.has_structural_errors() {
            let has_broken_open_header = idx.file_index(&doc.path).is_some_and(|fi| {
                let reachable = idx.reachable_files(fi);
                self.docs.values().any(|other| {
                    other.path != doc.path
                        && idx.file_index(&other.path).is_some_and(|ofi| reachable.contains(&(ofi as u32)))
                        && (other.dirty || other.ahead() || idx.diagnostics(&other.path).is_some_and(|d| d.has_structural_errors()))
                })
            });
            if !has_broken_open_header {
                if self.has_pending_input() {
                    let pending_path = PathBuf::from(&doc.path);
                    self.diag_pending.insert(pending_path);
                    return false;
                }
                let expected = self.consumed_seq;
                let input_seq = &self.input_seq;
                let cancel_fn = move || input_seq.load(std::sync::atomic::Ordering::Acquire) != expected;
                let overlay = super::Overlay(&self.docs, self.index.as_ref());
                let q = crate::query::Query::new(idx, &overlay).with_cancel(&cancel_fn);
                let Some(sem) = crate::diagnostics::analyze_semantic(&q, &doc.path, doc.text.as_ref(), data, mode) else {
                    // Cancelled by newer client input; schedule an idle retry so stale diagnostics are replaced.
                    let pending_path = PathBuf::from(&doc.path);
                    self.diag_pending.insert(pending_path);
                    return false;
                };
                combined.extend(sem);
                combined.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.code.cmp(&b.code)));
                combined.dedup();
            }
        }

        let doc_path = doc.path.clone();
        let doc_version = doc.version;
        let doc_text = Arc::clone(&doc.text);
        self.diag_pending.remove(Path::new(&doc_path));

        let digest = crate::diagnostics::FileDiagData::digest_of(&combined);
        if self.diag_cache.get(&key) == Some(&(doc_version, digest)) {
            return true;
        }
        self.diag_cache.insert(key, (doc_version, digest));

        let items: Vec<Value> = if combined.is_empty() {
            Vec::new()
        } else {
            let text = doc_text.as_ref();
            let li = crate::LineIndex::new(text);
            combined
                .iter()
                .map(|d| {
                    let (sl, sc) = super::position::offset_to_position(text, &li, d.start);
                    let (el, ec) = super::position::offset_to_position(text, &li, d.end);
                    json!({
                        "range": {
                            "start": {"line": sl, "character": sc},
                            "end": {"line": el, "character": ec},
                        },
                        "severity": d.severity.lsp_code(),
                        "code": d.code.as_str(),
                        "source": "lightspeed",
                        "message": d.message,
                    })
                })
                .collect()
        };
        let mut params = json!({
            "uri": super::position::path_to_uri(&doc_path),
            "diagnostics": items,
        });
        if let Some(v) = doc_version {
            params["version"] = json!(v);
        }
        out.push(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": params,
        }));
        true
    }

    /// Publishes empty diagnostics for all currently open documents (used when diagnostics are toggled off).
    pub(in crate::lsp) fn clear_all_diagnostics(&self, out: &mut Vec<Value>) {
        for doc in self.docs.values() {
            let mut params = json!({
                "uri": super::position::path_to_uri(&doc.path),
                "diagnostics": [],
            });
            if let Some(v) = doc.version {
                params["version"] = json!(v);
            }
            out.push(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": params,
            }));
        }
    }

    /// Flushes debounced or cancelled diagnostics for open documents once their hold expires.
    pub(in crate::lsp) fn flush_pending_diagnostics(&mut self, out: &mut Vec<Value>) -> bool {
        if self.diag_pending.is_empty() {
            self.diag_due = None;
            return false;
        }
        if !self.diagnostics_mode().is_enabled() {
            self.diag_pending.clear();
            self.diag_due = None;
            return false;
        }
        if let Some(due) = self.diag_due {
            if std::time::Instant::now() < due {
                return false;
            }
            self.diag_due = None;
        }
        if self.partial_index
            || self.building.is_some()
            || self.cdb_reload_after_build
            || self.index.as_ref().is_none_or(Index::is_dirty)
        {
            return false;
        }
        let pending: Vec<PathBuf> = self.diag_pending.iter().cloned().collect();
        let mut flushed = false;
        for (i, p) in pending.iter().enumerate() {
            let Some(s) = p.to_str() else {
                self.diag_pending.remove(p);
                continue;
            };
            let key = path_key(s);
            let ready = self.docs.get(&key).map(|d| !d.dirty && !d.ahead());
            match ready {
                None => {
                    self.diag_pending.remove(p);
                }
                Some(false) => {
                    // Still dirty or ahead; leave in `diag_pending` for the next idle turn.
                }
                Some(true) => {
                    if self.index.as_ref().is_none_or(|i| i.diagnostics(s).is_none()) {
                        self.diag_pending.remove(p);
                        continue;
                    }
                    if !self.publish_diagnostics(s, out) {
                        for rem in &pending[i + 1..] {
                            self.diag_pending.insert(rem.clone());
                        }
                        return true;
                    }
                    flushed = true;
                }
            }
        }
        flushed
    }

    /// Publishes Phase 1 diagnostics for all currently open documents.
    pub(in crate::lsp) fn publish_all_diagnostics(&mut self, out: &mut Vec<Value>) {
        if !self.diagnostics_mode().is_enabled()
            || self.partial_index
            || self.building.is_some()
            || self.cdb_reload_after_build
            || self.index.as_ref().is_none_or(Index::is_dirty)
        {
            return;
        }
        let paths: Vec<String> = self.docs.values().map(|d| d.path.clone()).collect();
        for (i, p) in paths.iter().enumerate() {
            if !self.publish_diagnostics(p, out) {
                for rem in &paths[i + 1..] {
                    self.diag_pending.insert(PathBuf::from(rem));
                }
                return;
            }
        }
    }
}
