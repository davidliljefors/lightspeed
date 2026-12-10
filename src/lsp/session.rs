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
        std::thread::spawn(move || {
            let mut input = input;
            loop {
                match read_frame(&mut input) {
                    Ok(Some(buf)) => match serde_json::from_slice::<Value>(&buf) {
                        Ok(v) => {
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
            let wait = if (!self.fs_dirty.is_empty() || self.index.as_ref().is_some_and(|i| i.has_queued_stale())) && self.building.is_none() {
                Duration::from_millis(1)
            } else if self.building.is_some() {
                Duration::from_millis(100)
            } else {
                IDLE_FLUSH
            };
            let next = match queue.pop_front() {
                Some(m) => Ok(m),
                None => rx.recv_timeout(wait),
            };
            if next.is_ok() {
                queue.extend(rx.try_iter());
            }
            match next {
                Ok(Msg::Rpc(v)) => {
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
                        self.fs_dirty.insert(p);
                    }
                }
                Ok(Msg::Rescan) => {
                    self.inc_cache.clear();
                    // The watcher lost events: compare every stored file with the disk.
                    if let Some(idx) = self.index.as_ref() {
                        let stale = idx.texts.stale_paths();
                        crate::log!("lightspeed: file watcher lost events; {} changed files found", stale.len());
                        for mut p in stale {
                            normalize_path(&mut p);
                            self.fs_dirty.insert(p);
                        }
                    }
                }
                Ok(Msg::Indexed(idx, ms)) => {
                    self.install_index(*idx, ms);
                    self.building = None;
                    if std::mem::take(&mut self.progress_started) {
                        out.push(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": PROGRESS_TOKEN, "value": {"kind": "end", "message": "done"}}}));
                    }
                    // Buffers opened while the build ran.
                    self.apply_pending();
                    self.refresh_tokens(&mut out);
                    if let Some(idx) = self.index.as_mut() {
                        for d in self.docs.values() {
                            idx.warm(&d.path, &d.text);
                        }
                    }
                    self.publish_all_inactive_regions(&mut out);
                }
                Ok(Msg::Eof) | Err(RecvTimeoutError::Disconnected) => return i32::from(!self.shutdown),
                Err(RecvTimeoutError::Timeout) => {
                    let applied = self.apply_detailed(false);
                    if applied.changed || self.regions_dirty {
                        self.regions_dirty = false;
                        if applied.refresh_tokens {
                            self.refresh_tokens(&mut out);
                        }
                        self.publish_all_inactive_regions(&mut out);
                    } else if let Some(idx) = self.index.as_mut()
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

    pub(in crate::lsp) fn install_index(&mut self, idx: Index, ms: f64) {
        crate::log!("lightspeed: indexed {} files, {} symbols in {:.0} ms", idx.live_files().count(), idx.db.len(), ms);
        crate::log!("{}", idx.stats.report(rayon::current_num_threads()));
        crate::log!("{}", idx.memory_report());
        let (store, shared): (_, _) = (idx.texts.clone(), idx.shared.clone());
        let files: Vec<(String, bool)> = idx.live_files().map(|(_, f)| (f.path.clone(), f.is_tu)).collect();
        self.index = Some(idx);
        // Every file is needed sooner or later; compress them all and warm header directives in the background.
        let _ = std::thread::Builder::new().name("lightspeed-texts".into()).spawn(move || {
            use rayon::prelude::*;
            let t = std::time::Instant::now();
            files.par_iter().for_each(|(p, is_tu)| {
                if let Some(text) = store.get(p)
                    && !*is_tu
                {
                    shared.warm_header(p, &text);
                }
            });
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
            ["compile_commands.json", "build/compile_commands.json", "out/compile_commands.json"]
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
        if cdb_path.is_none() && !use_ninja {
            warning = Some("lightspeed: no compile_commands.json found (workspace root, build/, out/); nothing indexed".into());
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
        match self.events.clone().filter(|_| self.background) {
            Some(tx) => {
                let progress = Arc::new(Progress::default());
                self.building = Some(progress.clone());
                // Parsing a huge compile database must not delay the `initialize` reply.
                let spawned = std::thread::Builder::new().name("lightspeed-index".into()).stack_size(16 << 20).spawn(move || {
                    let cdb = load(cdb_path);
                    let idx = Index::build_with(cdb, cfg, Some(&progress));
                    let _ = tx.send(Msg::Indexed(Box::new(idx), t0.elapsed().as_secs_f64() * 1e3));
                });
                if let Err(e) = spawned {
                    eprintln!("lightspeed: cannot start indexing thread: {e}");
                    self.building = None;
                }
            }
            None => {
                let idx = Index::build(load(cdb_path), cfg);
                self.install_index(idx, t0.elapsed().as_secs_f64() * 1e3);
            }
        }
        if let (Some(root), Some(tx)) = (root, self.events.clone()) {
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
                    for p in ev.paths.into_iter().filter(|p| is_source_ext(p) || (moved && p.extension().is_none())) {
                        let _ = tx.send(Msg::Fs(p));
                    }
                }
            });
            if let Ok(mut w) = w
                && w.watch(Path::new(root), RecursiveMode::Recursive).is_ok()
            {
                self._watcher = Some(w);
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
        for (&key, d) in self.docs.iter_mut() {
            if !d.dirty {
                // Beyond the eager limit nothing else refreshes a stale open file.
                if !defer && idx.take_stale(&d.path) {
                    idx.update(&d.path, Some(&d.text));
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
                idx.update(&d.path, Some(&d.text));
                changed = true;
                if stale {
                    refresh_tokens = true;
                } else {
                    edited_docs.push(key);
                }
            }
            d.indexed = Some(d.text.clone());
        }
        // Without a budget a checkout touching thousands of files would block requests until it is indexed.
        let deadline = self.background.then(|| std::time::Instant::now() + FS_SLICE);
        let mut gone_dirs = Vec::new();
        let mut known_dirs: Option<hashbrown::HashSet<u64>> = None;
        while let Some(p) = self.fs_dirty.iter().next().cloned() {
            self.fs_dirty.remove(&p);
            // The editor's buffer is the truth for open files.
            if self.docs.contains_key(&path_key(&p)) {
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
                idx.update(&p, None);
                changed = true;
                refresh_tokens = true;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break;
            }
        }
        // Files whose headers changed their macros are re-analysed, within the same time budget.
        while !defer && idx.has_queued_stale() && !deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            let Some(p) = idx.next_stale() else { break };
            let open = self.docs.get(&path_key(&p)).map(|d| d.text.clone());
            idx.update(&p, open.as_deref());
            changed = true;
            refresh_tokens = true;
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
}
